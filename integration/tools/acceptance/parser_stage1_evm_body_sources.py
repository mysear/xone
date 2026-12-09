"""Reverify attribution of three canonical EVM bodies across a source transition."""

from pathlib import Path

from launch_quote_windows import run_case
from parser_build_manifest import verify_build_artifact
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_evm_body_runtime import BODY_RUNTIME_ROLES, approved_runtime_policy, read_body_wire_input, verify_body_runtime
from parser_field_journal import (ANCHOR_FIELDS, INTERVAL_FIELDS, MAX_OFFSET, NATIVE_UNIT_SCOPE, PAYLOAD_INTERVAL_VERSION,
                                  UNIT_FIELDS, verify_native_units)
from parser_field_router import approved_input, snapshot_key
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_field_writer import valid_checkpoint_shape


SCOPE = 'STAGE1_EVM_BODY_SOURCE_TRANSITION'
TIP_ROLES = BODY_RUNTIME_ROLES
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'targets_sha256', 'chain_key',
                   'sources', 'checkpoints', 'interval'}
REPORT_FIELDS = {'version', 'scope', 'reference', 'unit_sha256', 'unit_kind', 'source'}
SOURCE_FIELDS = {'provider_id', 'provider_sha256', 'rpc_body_sha256', 'body_coverage_scope'}
FENCE = ('schema_version', 'owner_service', 'owner_assignment_version', 'canonical_epoch',
         'scope_hash', 'adapter_set_hash')
RAW_JOURNAL_APPROVAL_VERSION = 3


def validate_approval(approval, manifest_sha256, targets_sha256, targets):
    version = approval.get('version') if isinstance(approval, dict) else None
    required = APPROVAL_FIELDS
    if version in (2, RAW_JOURNAL_APPROVAL_VERSION):
        required = required | {'runtime'}
    if version == RAW_JOURNAL_APPROVAL_VERSION:
        required = required | {'units_directory'}
    require(fields(approval, required) and uint(version, 1, RAW_JOURNAL_APPROVAL_VERSION) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == manifest_sha256 and approval['targets_sha256'] == targets_sha256
            and matches(r'evm:[1-9][0-9]*', approval['chain_key']) and approval['chain_key'] in targets
            and fields(approval['sources'], {'primary', 'backup'})
            and fields(approval['checkpoints'], set(TIP_ROLES)), 'STAGE1_EVM_BODY_SOURCE_APPROVAL')
    sources = approval['sources']
    require(all(fields(source, {'operator', 'provider_sha256'})
                and matches(r'[a-z0-9][a-z0-9._-]{0,127}', source['operator']) and digest(source['provider_sha256'])
                and source['provider_sha256'] != '0' * 64 for source in sources.values())
            and all(sources['primary'][key] != sources['backup'][key] for key in ('operator', 'provider_sha256')),
            'STAGE1_EVM_BODY_SOURCE_ENDPOINT_APPROVAL')
    if version >= 2:
        approved_runtime_policy(approval['runtime'])
    if version == RAW_JOURNAL_APPROVAL_VERSION:
        directory = approval['units_directory']
        require(isinstance(directory, str) and directory and '\0' not in directory and not Path(directory).is_absolute(),
                'STAGE1_EVM_BODY_SOURCE_UNITS_DIRECTORY')


def observation_time(times):
    return isinstance(times, list) and len(times) == 2 and uint(times[0], 1) and uint(times[1], times[0])


def anchored_tip(checkpoint, report, chain, unit_pin, provider_pin):
    require(valid_checkpoint_shape(checkpoint, minimum_version=2)
            and checkpoint['scope'] == 'PARSER_COMMITTED_CHECKPOINT'
            and checkpoint['unit_kind'] in ('BLOCK_COMMIT', 'ONLINE_BASELINE_COMMIT')
            and checkpoint['unit_sha256'] == unit_pin and digest(unit_pin)
            and all(digest(checkpoint[key]) for key in ('holder_sha256', 'topic_sha256'))
            and matches(r'[0-9a-f]{32}', checkpoint['topic_id']) and checkpoint['topic_id'] != '0' * 32
            and uint(checkpoint['partition'], 0, 0) and uint(checkpoint['begin_offset'], 0, MAX_OFFSET)
            and uint(checkpoint['next_offset'], checkpoint['begin_offset'] + 3, MAX_OFFSET)
            and observation_time(checkpoint['observation_unix_ms']), 'STAGE1_EVM_BODY_SOURCE_TIP')
    require(fields(report, REPORT_FIELDS) and uint(report['version'], 1, 1)
            and report['scope'] == 'EVM_COMMITTED_BODY_SOURCE' and report['unit_sha256'] == unit_pin
            and report['unit_kind'] == checkpoint['unit_kind']
            and snapshot_key(report['reference']) == snapshot_key(checkpoint['reference'])
            and report['reference']['block']['chain_key'] == chain, 'STAGE1_EVM_BODY_SOURCE_UNIT_BINDING')
    source = report['source']
    require(fields(source, SOURCE_FIELDS) and source['provider_sha256'] == provider_pin
            and source['provider_id'] == 'rpc-' + provider_pin[:24] and digest(source['rpc_body_sha256'])
            and source['body_coverage_scope'] in ('all-header-body-transactions',
                                                 'canonical-header-transactions/system-observations-isolated'),
            'STAGE1_EVM_BODY_SOURCE_PROVIDER_BINDING')
    return dict(checkpoint, source=source)


def verify_transition(tips, interval, *, require_raw_units=False):
    primary, first, continued = (tips[role] for role in TIP_ROLES)
    old, new, last = (row['reference'] for row in (primary, first, continued))
    require(all(snapshot_key(old[key]) == snapshot_key(new[key]) == snapshot_key(last[key]) for key in FENCE)
            and all(primary[key] == first[key] == continued[key] for key in ('holder_sha256', 'topic_id', 'topic_sha256'))
            and old['writer_epoch'] <= new['writer_epoch'] == last['writer_epoch']
            and old['journal_seq'] < new['journal_seq'] and new['journal_seq'] + 1 == last['journal_seq']
            and new['online_generation'] == last['online_generation']
            and ((new['online_generation'] == old['online_generation'] and new['writer_epoch'] == old['writer_epoch']
                  and first['unit_kind'] == 'BLOCK_COMMIT')
                 or (new['online_generation'] > old['online_generation'] and first['unit_kind'] == 'ONLINE_BASELINE_COMMIT'))
            and continued['unit_kind'] == 'BLOCK_COMMIT', 'STAGE1_EVM_BODY_SOURCE_TRANSITION')
    for earlier, later in ((primary, first), (first, continued)):
        parent, block = (row['reference']['block'] for row in (earlier, later))
        require(earlier['next_offset'] <= later['begin_offset']
                and earlier['observation_unix_ms'][1] <= later['observation_unix_ms'][0]
                and parent['number_or_slot'] + 1 == block['number_or_slot'] and parent['hash'] == block['parent_hash']
                and parent['timestamp_ms'] <= block['timestamp_ms'], 'STAGE1_EVM_BODY_SOURCE_CONTINUITY')
    interval_version = PAYLOAD_INTERVAL_VERSION if require_raw_units else 2
    require(fields(interval, INTERVAL_FIELDS) and uint(interval['version'], interval_version, interval_version)
            and interval['scope'] == 'PARSER_COMMITTED_JOURNAL_INTERVAL' and uint(interval['partition'], 0, 0)
            and all(interval[key] == primary[key] for key in ('topic_id', 'topic_sha256'))
            and interval['old_checkpoint_sha256'] == primary['checkpoint_sha256']
            and interval['new_checkpoint_sha256'] == continued['checkpoint_sha256']
            and observation_time(interval['observation_unix_ms'])
            and interval['observation_unix_ms'][0] >= continued['observation_unix_ms'][1],
            'STAGE1_EVM_BODY_SOURCE_INTERVAL_BINDING')
    rows = interval['units']
    row_fields = UNIT_FIELDS | {'commit_payload_sha256'} if require_raw_units else UNIT_FIELDS
    require(isinstance(rows, list) and len(rows) in (3, 4)
            and all(fields(row, row_fields) and uint(row['producer_id'], 0, MAX_OFFSET)
                    and uint(row['producer_epoch'], 0, 32767) for row in rows), 'STAGE1_EVM_BODY_SOURCE_INTERVAL_ROWS')
    if require_raw_units:
        require(all(digest(row['commit_payload_sha256']) and row['commit_payload_sha256'] == row['unit_sha256'] for row in rows),
                'STAGE1_EVM_BODY_SOURCE_COMMIT_PAYLOAD_PIN')
    for receipt, row in zip((primary, first, continued), (rows[0], rows[-2], rows[-1]), strict=True):
        require(all(snapshot_key(receipt[key]) == snapshot_key(row[key]) for key in ANCHOR_FIELDS),
                'STAGE1_EVM_BODY_SOURCE_INTERVAL_TIP')
    if len(rows) == 4:
        revoked = rows[1]
        require(revoked['unit_kind'] == 'ONLINE_SCOPE_REVOKED' and first['unit_kind'] == 'ONLINE_BASELINE_COMMIT'
                and snapshot_key(revoked['reference']) == snapshot_key(dict(old, journal_seq=old['journal_seq'] + 1))
                and new['journal_seq'] == old['journal_seq'] + 2 and digest(revoked['unit_sha256'])
                and uint(revoked['begin_offset'], primary['next_offset'], MAX_OFFSET)
                and uint(revoked['next_offset'], revoked['begin_offset'] + 3, first['begin_offset']),
                'STAGE1_EVM_BODY_SOURCE_REVOCATION')
    else:
        require(new['journal_seq'] == old['journal_seq'] + 1, 'STAGE1_EVM_BODY_SOURCE_SEQUENCE')
    producers = {}
    for row in rows:
        producer = row['producer_id'], row['producer_epoch']
        require(producers.setdefault(row['reference']['writer_epoch'], producer) == producer,
                'STAGE1_EVM_BODY_SOURCE_PRODUCER_MISMATCH')
    if old['writer_epoch'] != new['writer_epoch']:
        previous, active = producers[old['writer_epoch']], producers[new['writer_epoch']]
        require(previous[0] != active[0] or previous[1] < active[1], 'STAGE1_EVM_BODY_SOURCE_PRODUCER_EPOCH')


def verify_stage1_evm_body_sources(approval_path, pin, *, candidate, manifest_sha256, targets_sha256,
                                  targets, auditor, output, timeout):
    result = dict(version=1, scope=SCOPE, verdict='NOT_EVALUATED', approval_sha256=pin,
                  recorded_owner_accepted_sockets_verified=False, raw_journal_units_verified=False)
    if approval_path is None:
        return result
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, pin, MAX_POLICY_BYTES)
    validate_approval(approval, manifest_sha256, targets_sha256, targets)
    with_runtime = approval['version'] >= 2
    with_raw_units = approval['version'] == RAW_JOURNAL_APPROVAL_VERSION
    result['version'] = approval['version']
    verify_build_artifact(candidate, 'go-source-evidence', auditor)
    output.mkdir(mode=0o700)
    tips = {}
    wires = {}
    for role in TIP_ROLES:
        entry = approval['checkpoints'][role]
        expected = {'checkpoint', 'receipt', 'unit', 'wire'} if with_runtime else {'checkpoint', 'receipt', 'unit'}
        require(fields(entry, expected), 'STAGE1_EVM_BODY_SOURCE_INPUT')
        checkpoint_path, checkpoint_pin = approved_input(approval_path.parent, entry['checkpoint'])
        receipt_path, receipt_pin = approved_input(approval_path.parent, entry['receipt'])
        unit_path, unit_pin = approved_input(approval_path.parent, entry['unit'])
        checkpoint = pinned_json(checkpoint_path, checkpoint_pin, MAX_POLICY_BYTES)
        report_path = output / f'{role}.json'
        ran = run_case([str(auditor), '--verify-committed-evm-body-source', str(receipt_path),
                        '--expected-receipt-sha256', receipt_pin, '--unit', str(unit_path),
                        '--expected-unit-sha256', unit_pin], report_path, timeout)
        require(ran['status'] == 'PASSED', 'STAGE1_EVM_BODY_SOURCE_VALIDATION')
        from launch_parser_windows import read_object

        report, report_pin = read_object(report_path, MAX_POLICY_BYTES)
        provider = approval['sources']['primary' if role == 'primary' else 'backup']['provider_sha256']
        tips[role] = dict(anchored_tip(checkpoint, report, approval['chain_key'], unit_pin, provider),
                          checkpoint_sha256=checkpoint_pin, receipt_sha256=receipt_pin, verifier_sha256=report_pin)
        if with_runtime:
            wires[role] = read_body_wire_input(approval_path.parent, entry['wire'], tips[role], receipt_path,
                                               approval['chain_key'])
    interval_path, interval_pin = approved_input(approval_path.parent, approval['interval'])
    interval = pinned_json(interval_path, interval_pin, MAX_POLICY_BYTES)
    verify_transition(tips, interval, require_raw_units=with_raw_units)
    if with_raw_units:
        rows = interval['units']
        expected = dict(version=2, scope=NATIVE_UNIT_SCOPE, verdict='PASS', interval_sha256=interval_pin,
                        unit_count=len(rows), topic_id=interval['topic_id'], begin_offset=rows[0]['begin_offset'],
                        next_offset=rows[-1]['next_offset'])
        verifier = verify_native_units(candidate, auditor, interval_path, interval_pin,
                                       approval_path.parent / approval['units_directory'], expected, timeout)
        result.update(raw_journal_units_verified=True, raw_journal_unit_verifier_sha256=verifier)
    if with_runtime:
        runtime = verify_body_runtime(approval_path.parent, approval['runtime'], wires, candidate, manifest_sha256)
        result.update(recorded_owner_runtime=runtime,
                      recorded_owner_accepted_sockets_verified=runtime['accepted_sockets_verified'])
    verify_build_artifact(candidate, 'go-source-evidence', auditor)
    return dict(result, verdict='PASS', verifier_manifest_sha256=manifest_sha256, targets_sha256=targets_sha256,
                recorded_owner_build_verified=with_runtime, chain_key=approval['chain_key'], checkpoints=tips,
                interval_sha256=interval_pin)
