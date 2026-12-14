"""Replay a Router's archive recovery during an independently verified isolation window."""

from hashlib import sha256
from pathlib import Path

from parser_field_capacity_workload import isolation_window, journal_positions
from parser_field_evidence import CaptureReader, digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_router import approved_input, bind_router_runtime, observation_bounds, snapshot_key
from parser_field_router_sampler import ARCHIVE_CAPTURE_SCOPE, archive_path, validate_router_policy
from parser_field_sampler import MAX_CAPTURE_BYTES, MAX_POLICY_BYTES, pinned_json, pinned_json_with_size
from parser_runtime_receipt import read_runtime_receipt
from parser_s3_archive_evidence import MAX_OBJECT_BYTES, archive_objects, verify_provider_archive


SCOPE = 'FIELD_ROUTER_ARCHIVE_RECOVERY'
RECEIPT_SCOPE = 'ROUTER_ARCHIVE_RECOVERY'
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'parser_capture_sha256', 'parser_release_approval_sha256',
                   'writer_checkpoint_approval_sha256', 'writer_journal_approval_sha256', 'zone_approval_sha256',
                   'native_event_id', 'event_id', 'nonce', 'recovery_clock_uncertainty_ms',
                   'checkpoint', 'policy', 'capture', 'runtime'}
CAPTURE_FIELDS = {'version', 'scope', 'policy_sha256', 'samples'}
RECEIPT_FIELDS = {'version', 'scope', 'chain_key', 'config', 'manifest_sha256', 'payload_sha256',
                  'checkpoint_reference', 'checkpoint_cursor', 'activated_reference', 'activated_cursor',
                  'topic_id', 'recovery_unix_ns'}
MANIFEST_FIELDS = {'schema_version', 'codec', 'reference', 'cursor', 'payload', 'sha256', 'size'}
MAX_MANIFEST_BYTES = 64 << 10
MAX_OFFSET = (1 << 63) - 1
MAX_CLOCK_UNCERTAINTY_MS = 60_000
PUBLISHED_KINDS = {'ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT', 'REORG_COMMIT'}
ERA_FIELDS = ('schema_version', 'owner_service', 'owner_assignment_version', 'writer_epoch', 'canonical_epoch',
              'scope_hash', 'adapter_set_hash')


def read_archive_samples(capture, policy, policy_sha256):
    require(fields(capture, CAPTURE_FIELDS) and uint(capture['version'], 1, 1) and capture['scope'] == ARCHIVE_CAPTURE_SCOPE
            and capture['policy_sha256'] == policy_sha256 and isinstance(capture['samples'], list)
            and len(capture['samples']) == policy['sample_count'], 'FIELD_ARCHIVE_CAPTURE')
    clock = policy['clock_uncertainty_ms']
    reader = CaptureReader(clock)
    request = {'path': archive_path(policy['chain_key'])}
    samples, wall_offsets = [], []
    receipt = None
    for wire in capture['samples']:
        body = reader.read(wire, request)
        elapsed = wire['finished_ms'] - wire['started_ms']
        require(elapsed <= policy['max_sample_ms'] + 1 and (not samples or policy['interval_ms'] <= (
                wire['started_ms'] - samples[-1]['wire']['started_ms']) <= policy['max_sample_gap_ms']),
                'FIELD_ARCHIVE_CAPTURE_CADENCE')
        wall_offsets.extend((wire['started_unix_ms'] - wire['started_ms'], wire['unix_ms'] - wire['finished_ms']))
        start, end = observation_bounds(wire, clock)
        if wire['status'] == 200:
            version = body.get('version') if isinstance(body, dict) else None
            expected = RECEIPT_FIELDS | ({'object_reads'} if version in (2, 3) else set())
            require(wire['failure'] is None and fields(body, expected) and uint(version, 1, 3)
                    and body['scope'] == RECEIPT_SCOPE and body['chain_key'] == policy['chain_key']
                    and body['config'] == policy['config'], 'FIELD_ARCHIVE_ROUTER_RECEIPT')
            require(receipt is None or snapshot_key(receipt) == snapshot_key(body), 'FIELD_ARCHIVE_RECEIPT_CHANGED')
            receipt = body
        elif wire['status'] == 503:
            require(wire['failure'] is None and body == {'error': 'ARCHIVE_RECOVERY_EVIDENCE_UNAVAILABLE'},
                    'FIELD_ARCHIVE_UNREADY_RESPONSE')
        else:
            require(wire['status'] is None and wire['failure'] == 'IO', 'FIELD_ARCHIVE_UNEXPECTED_RESPONSE')
        samples.append(dict(wire=wire, started=start, ended=end))
    require(reader.clock_discontinuities == 0 and max(wall_offsets) - min(wall_offsets) <= 2 * (clock + 2),
            'FIELD_ARCHIVE_CLOCK')
    return receipt, samples


def read_archive_manifest(root, approved):
    require(fields(approved, {'manifest', 'payload_sha256'}), 'FIELD_ARCHIVE_CHECKPOINT_APPROVAL')
    path, pin = approved_input(root, approved['manifest'])
    require(digest(approved['payload_sha256']) and approved['payload_sha256'] != '0' * 64 and pin != '0' * 64,
            'FIELD_ARCHIVE_CHECKPOINT_DIGEST')
    manifest, size = pinned_json_with_size(path, pin, MAX_MANIFEST_BYTES)
    require((fields(manifest, MANIFEST_FIELDS) or fields(manifest, MANIFEST_FIELDS | {'shard_sha256'}))
            and uint(manifest['schema_version'], 2, 2)
            and manifest['codec'] == 'dex.v1.OwnerBootstrap/protobuf' and manifest['payload'] == 'bootstrap.pb'
            and manifest['sha256'] == approved['payload_sha256'] and uint(manifest['size'], 1, MAX_OBJECT_BYTES)
            and isinstance(manifest['reference'], dict) and fields(manifest['cursor'], {'topic', 'partition', 'next_offset'}),
            'FIELD_ARCHIVE_CHECKPOINT_MANIFEST')
    return manifest, pin, archive_objects(manifest, pin, size)


def verify_archive_manifest(manifest, pin, receipt):
    require(receipt['version'] in (1, 3 if 'shard_sha256' in manifest else 2), 'FIELD_ARCHIVE_ROUTER_RECEIPT')
    require(receipt['manifest_sha256'] == pin and receipt['payload_sha256'] == manifest['sha256'],
            'FIELD_ARCHIVE_CHECKPOINT_DIGEST')
    cursor = receipt['checkpoint_cursor']
    require(snapshot_key(manifest['reference']) == snapshot_key(receipt['checkpoint_reference'])
            and snapshot_key(manifest['cursor']) == snapshot_key(dict(topic=cursor['topic'], partition=cursor['partition'],
                                                                     next_offset=str(cursor['offset']))),
            'FIELD_ARCHIVE_CHECKPOINT_MANIFEST')


def check_runtime_without_http(root, approvals, candidate, manifest_sha256, parser_instances):
    from parser_field_release import approved_periods, instance_key, socket_key

    require(fields(approvals, {'instance', 'before', 'after'}), 'FIELD_ROUTER_RUNTIME_APPROVAL')
    pins = {name: approved_input(root, approvals[name]) for name in ('before', 'after')}
    receipts = {pin: read_runtime_receipt(path, pin, candidate, manifest_sha256) for path, pin in pins.values()}
    _, _, period, runtime = approved_periods([approvals['instance']], receipts, 'dex-router')[0]
    require(all(period[name + '_sha256'] == pins[name][1] for name in pins), 'FIELD_ROUTER_RUNTIME_PIN')
    require(all(instance_key(runtime) != process and socket_key(runtime) != socket for process, socket in parser_instances),
            'FIELD_ROUTER_RUNTIME_REUSED')


def verify_journal_recovery(receipt, checkpoints, units):
    new, continued = (checkpoints['checkpoints'][name] for name in ('new', 'continued'))
    topic_id, topic_sha256 = new['topic_id'], new['topic_sha256']
    require(matches(r'[0-9a-f]{32}', topic_id) and topic_id != '0' * 32 and receipt['topic_id'] == topic_id
            and continued['topic_id'] == topic_id and digest(topic_sha256)
            and continued['topic_sha256'] == topic_sha256, 'FIELD_ARCHIVE_TOPIC_IDENTITY')
    positions = journal_positions(units)
    indices = []
    for name in ('checkpoint', 'activated'):
        cursor = receipt[f'{name}_cursor']
        require(fields(cursor, {'topic', 'partition', 'offset'}) and matches(r'[A-Za-z0-9._-]{1,249}', cursor['topic'])
                and cursor['topic'] not in ('.', '..') and sha256(cursor['topic'].encode()).hexdigest() == topic_sha256
                and uint(cursor['partition'], 0, 0)
                and uint(cursor['offset'], new['next_offset'], min(continued['next_offset'], MAX_OFFSET)),
                'FIELD_ARCHIVE_CURSOR')
        index = positions.get(cursor['offset'])
        ref = receipt[f'{name}_reference']
        require(index is not None and snapshot_key(units[index]['reference']) == snapshot_key(ref)
                and units[index]['unit_kind'] in PUBLISHED_KINDS, 'FIELD_ARCHIVE_JOURNAL_ANCHOR')
        indices.append(index)
    first, last = indices
    require(first <= last, 'FIELD_ARCHIVE_JOURNAL_ORDER')
    parent = new['reference']
    for index in range(first, last + 1):
        row = units[index]
        ref = row['reference']
        require(all(ref[key] == parent[key] for key in ERA_FIELDS)
                and (index == first or row['unit_kind'] in ('ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT')),
                'FIELD_ARCHIVE_JOURNAL_ERA')
    return units[first]['unit_sha256'], units[last]['unit_sha256']


def verify_recovery_time(receipt, samples, runtime, policy, zone, clock_ms):
    observed = receipt['recovery_unix_ns']
    require(isinstance(observed, list) and len(observed) == 2 and uint(observed[0], 1)
            and uint(observed[1], observed[0] + 1), 'FIELD_ARCHIVE_RECOVERY_TIME')
    clock = clock_ms * NS_PER_MS
    start, end = observed[0] - clock, observed[1] + clock
    runtime_clock = policy['clock_uncertainty_ms'] * NS_PER_MS
    require(zone[0] <= start < end <= zone[1] and runtime['opening_unix_ns'] + runtime_clock <= start
            and end <= runtime['closing_unix_ns'] - runtime_clock, 'FIELD_ARCHIVE_RECOVERY_TIME')
    index = next((index for index, row in enumerate(samples) if row['wire']['status'] == 200
                  and end <= row['started'] and row['ended'] <= zone[1]), None)
    return [start, end], max(0, observed[1] - observed[0] - 2 * clock), index


def verify_archive_recovery(approval_path, approval_sha256, *, parser_release, candidate, capture,
                            journal_units, parser_instances):
    report = parser_release['observation']
    journal = parser_release['writer_journal_interval']
    checkpoints = parser_release['writer_checkpoints']
    fault = parser_release['zone_fault']
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True
            and uint(checkpoints['version'], 2, 2) and checkpoints['writer_checkpoint_evidence_verified'] is True
            and uint(journal['version'], 2, 2) and journal['writer_journal_verified'] is True
            and uint(journal['post_return_units'], 1), 'FIELD_ARCHIVE_REQUIRES_COMMITTED_JOURNAL')
    zone = isolation_window(fault)
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    version = approval.get('version') if isinstance(approval, dict) else None
    expected = APPROVAL_FIELDS | ({'provider'} if version == 2 else set())
    require(fields(approval, expected) and uint(version, 1, 2) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == parser_release['manifest_sha256']
            and approval['parser_capture_sha256'] == parser_release['capture_sha256']
            and approval['parser_release_approval_sha256'] == parser_release['approval_sha256']
            and approval['writer_checkpoint_approval_sha256'] == checkpoints['approval_sha256']
            and approval['writer_journal_approval_sha256'] == journal['approval_sha256']
            and approval['zone_approval_sha256'] == fault['approval_sha256']
            and digest(approval['native_event_id']) and approval['native_event_id'] == fault['native_event_id']
            and approval['event_id'] == report['event_id'] and approval['nonce'] == capture['event']['nonce']
            and uint(approval['recovery_clock_uncertainty_ms'], 0, MAX_CLOCK_UNCERTAINTY_MS)
            and (version == 1 or digest(journal.get('evidence_sha256'))), 'FIELD_ARCHIVE_APPROVAL')
    root = approval_path.parent
    policy_path, policy_pin = approved_input(root, approval['policy'])
    policy = validate_router_policy(pinned_json(policy_path, policy_pin, MAX_POLICY_BYTES))
    require(policy['chain_key'] == report['chain_key'], 'FIELD_ARCHIVE_APPROVED_CHAIN')
    capture_path, capture_pin = approved_input(root, approval['capture'])
    receipt, samples = read_archive_samples(pinned_json(capture_path, capture_pin, MAX_CAPTURE_BYTES), policy, policy_pin)
    manifest, manifest_pin, objects = read_archive_manifest(root, approval['checkpoint'])
    result = dict(version=version, scope=SCOPE, verdict='INCONCLUSIVE', router_archive_recovery_verified=False,
                  router_accepted_sockets_verified=False,
                  archive_independent_fault_domain_verified=False, archive_provider=None,
                  approval_sha256=approval_sha256, manifest_sha256=approval['manifest_sha256'], capture_sha256=capture_pin,
                  parser_capture_sha256=approval['parser_capture_sha256'], chain_key=report['chain_key'],
                  event_id=approval['event_id'], native_event_id=approval['native_event_id'],
                  evidence_interval_sha256=journal.get('evidence_sha256'),
                  isolation_interval_unix_ns=list(zone))
    if 'shard_sha256' in manifest:
        result.update(checkpoint_shard_count=len(objects) - 1, checkpoint_payload_size=manifest['size'])
    if all(row['wire']['status'] is None for row in samples):
        check_runtime_without_http(root, approval['runtime'], candidate, approval['manifest_sha256'], parser_instances)
        return dict(result, reason='FIELD_ARCHIVE_RECEIPT_MISSING')
    runtime, _ = bind_router_runtime(root, approval['runtime'], samples, candidate, approval['manifest_sha256'],
                                     policy['clock_uncertainty_ms'], parser_instances)
    result['router_accepted_sockets_verified'] = runtime['router_accepted_sockets_verified']
    if receipt is None:
        return dict(result, reason='FIELD_ARCHIVE_RECEIPT_MISSING')
    start_unit, activated_unit = verify_journal_recovery(receipt, checkpoints, journal_units)
    verify_archive_manifest(manifest, manifest_pin, receipt)
    if 'object_reads' in receipt:
        require(fields(receipt['object_reads'], objects.keys()), 'FIELD_ARCHIVE_PROVIDER_OBJECT_READS')
    recovery, lower_ns, index = verify_recovery_time(receipt, samples, runtime, policy, zone,
                                                    approval['recovery_clock_uncertainty_ms'])
    if index is None:
        return dict(result, reason='FIELD_ARCHIVE_OBSERVATION_OUTSIDE_ISOLATION')
    budget = policy['max_recovery_ms'] * NS_PER_MS
    upper_ns = recovery[1] - recovery[0]
    verdict = 'PASS' if upper_ns <= budget else 'FAIL' if lower_ns > budget else 'INCONCLUSIVE'
    result.update(verdict=verdict, reason=None if verdict == 'PASS' else 'FIELD_ARCHIVE_RECOVERY_BUDGET',
                  router_archive_recovery_verified=verdict == 'PASS', topic_id=receipt['topic_id'],
                  checkpoint_manifest_sha256=receipt['manifest_sha256'], checkpoint_payload_sha256=receipt['payload_sha256'],
                  checkpoint_reference=receipt['checkpoint_reference'], checkpoint_cursor=receipt['checkpoint_cursor'],
                  checkpoint_unit_sha256=start_unit, activated_reference=receipt['activated_reference'],
                  activated_cursor=receipt['activated_cursor'], activated_unit_sha256=activated_unit,
                  recovery_unix_ns=recovery, max_recovery_ms=policy['max_recovery_ms'],
                  recovery_lower_ms=lower_ns // NS_PER_MS, recovery_upper_ms=(upper_ns + NS_PER_MS - 1) // NS_PER_MS,
                  matched_sample_index=index)
    if version == 2 and verdict == 'PASS':
        provider = approval['provider']
        if provider is None:
            return dict(result, verdict='INCONCLUSIVE', reason='FIELD_ARCHIVE_PROVIDER_APPROVAL_MISSING')
        verified, missing = verify_provider_archive(root, provider, receipt, objects, recovery, zone,
                                                     approval['recovery_clock_uncertainty_ms'])
        if missing is not None:
            return dict(result, verdict='INCONCLUSIVE', reason=missing)
        result.update(archive_independent_fault_domain_verified=True, archive_provider=verified)
    return result
