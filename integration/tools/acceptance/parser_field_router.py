"""Bind surviving Router view and cursor observations to a reverified Parser takeover."""

from hashlib import sha256
import json
from pathlib import Path

from parser_field_evidence import (
    ACCEPTED_SOCKET_FIELDS, CaptureReader, digest, fields, matches, nonempty, owner_block, owner_fence, require, uint,
)
from parser_field_fault import NS_PER_MS, sampler_origin
from parser_field_router_sampler import CAPTURE_SCOPE, replica_path, validate_router_policy
from parser_field_sampler import MAX_CAPTURE_BYTES, MAX_POLICY_BYTES, pinned_json
from parser_runtime_receipt import read_runtime_receipt


SCOPE = 'FIELD_ROUTER_CONSUMPTION'
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'parser_capture_sha256', 'parser_release_approval_sha256',
                   'writer_checkpoint_approval_sha256', 'writer_journal_approval_sha256', 'event_id', 'nonce',
                   'policy', 'capture', 'runtime'}
CAPTURE_FIELDS = {'version', 'scope', 'policy_sha256', 'samples'}
READY_FIELDS = {'version', 'chain_key', 'ready', 'readiness_scope', 'config', 'reference', 'cursor', 'quote_view_id',
                'graph_version', 'scope_pool_count', 'history_gaps'}
NATIVE_READY_FIELDS = READY_FIELDS | {'topic_id'}
ANCHORS = ('old', 'new', 'continued')


def approved_input(root, pin):
    require(fields(pin, {'path', 'sha256'}) and isinstance(pin['path'], str) and bool(pin['path'])
            and digest(pin['sha256']), 'FIELD_ROUTER_INPUT_PIN')
    return root / pin['path'], pin['sha256']


def checked_gaps(rows, *, parser=False):
    if parser and rows is None:
        return []
    require(isinstance(rows, list) and all(fields(row, {'from', 'to', 'reason'}) and uint(row['from'])
                                           and uint(row['to'], row['from']) and nonempty(row['reason'])
                                           for row in rows), 'FIELD_ROUTER_HISTORY_GAPS')
    return rows


def checked_history_gap_archive(row, chain):
    if 'history_gap_archive' not in row:
        return None
    archive = row['history_gap_archive']
    require(chain.startswith('solana:') and fields(archive, {'through', 'sha256'})
            and uint(archive['through'], 1) and digest(archive['sha256']),
            'FIELD_ROUTER_HISTORY_GAP_ARCHIVE')
    return archive


def snapshot_key(reference):
    # The wire schema uses JSON integers. Equality must distinguish true from 1.
    return json.dumps(reference, sort_keys=True, separators=(',', ':'))


def observation_bounds(wire, clock):
    return ((wire['started_unix_ms'] - clock) * NS_PER_MS, (wire['unix_ms'] + clock + 1) * NS_PER_MS)


def read_router_samples(capture, policy, policy_sha256, sides, topic_sha256, topic_id):
    require(fields(capture, CAPTURE_FIELDS) and uint(capture['version'], 1, 1)
            and capture['scope'] == CAPTURE_SCOPE and capture['policy_sha256'] == policy_sha256
            and isinstance(capture['samples'], list) and len(capture['samples']) == policy['sample_count'],
            'FIELD_ROUTER_CAPTURE')
    clock = policy['clock_uncertainty_ms']
    reader = CaptureReader(clock)
    request = {'path': replica_path(policy['chain_key'])}
    solana = policy['chain_key'].startswith('solana:')
    rows, offsets = [], []
    for wire in capture['samples']:
        body = reader.read(wire, request)
        elapsed = wire['finished_ms'] - wire['started_ms']
        require(elapsed <= policy['max_sample_ms'] + 1 and (not rows or (
                wire['started_ms'] - rows[-1]['wire']['started_ms'] >= policy['interval_ms'])),
                'FIELD_ROUTER_CAPTURE_CADENCE')
        offsets.extend((wire['started_unix_ms'] - wire['started_ms'], wire['unix_ms'] - wire['finished_ms']))
        start, end = observation_bounds(wire, clock)
        row = dict(wire=wire, started=start, ended=end, ready=False, result='UNAVAILABLE')
        if wire['status'] == 200:
            version = body.get('version') if isinstance(body, dict) else None
            ready_fields = NATIVE_READY_FIELDS if version == 2 else READY_FIELDS
            if isinstance(body, dict) and 'history_gap_archive' in body:
                ready_fields = ready_fields | {'history_gap_archive'}
            require(uint(version, 1, 2) and fields(body, ready_fields)
                    and wire['failure'] is None
                    and body['chain_key'] == policy['chain_key'] and body['ready'] is True
                    and body['readiness_scope'] == 'LOCAL_QUOTE_SCOPE' and body['config'] == policy['config']
                    and digest(body['quote_view_id']) and uint(body['graph_version']) and uint(body['scope_pool_count'], 1),
                    'FIELD_ROUTER_READY_RESPONSE')
            ref, cursor = body['reference'], body['cursor']
            require(fields(cursor, {'topic', 'partition', 'offset'}) and nonempty(cursor['topic'])
                    and sha256(cursor['topic'].encode()).hexdigest() == topic_sha256
                    and uint(cursor['partition'], 0, 0) and uint(cursor['offset'], 1, (1 << 63) - 1),
                    'FIELD_ROUTER_APPLIED_CURSOR')
            if version == 2:
                require(matches(r'[0-9a-f]{32}', body['topic_id']) and body['topic_id'] != '0' * 32
                        and body['topic_id'] == topic_id, 'FIELD_ROUTER_TOPIC_ID_MISMATCH')
            block = owner_block(ref, solana)
            require(all(owner_fence(side, {'readiness_scope': 'PARSER_STATE_SCOPE'}, ref, block, solana)
                        is not None for side in sides.values()), 'FIELD_ROUTER_REFERENCE')
            row.update(ready=True, result='READY', reference=ref, key=snapshot_key(ref), offset=cursor['offset'],
                       gaps=checked_gaps(body['history_gaps']), topic_id=body.get('topic_id'),
                       gap_archive=checked_history_gap_archive(body, policy['chain_key']))
        elif wire['status'] == 503:
            require(wire['failure'] is None and body == {'error': 'CHAIN_NOT_READY'}, 'FIELD_ROUTER_UNREADY_RESPONSE')
            row['result'] = 'NOT_READY'
        else:
            require(wire['status'] is None and wire['failure'] == 'IO', 'FIELD_ROUTER_UNEXPECTED_RESPONSE')
        rows.append(row)
    require(reader.clock_discontinuities == 0 and max(offsets) - min(offsets) <= 2 * (clock + 2),
            'FIELD_ROUTER_CLOCK')
    return rows


def bind_router_runtime(root, approvals, samples, candidate, manifest_sha256, clock, parser_instances):
    from parser_field_release import bind_runtime_wires, instance_key, socket_key

    require(fields(approvals, {'instance', 'before', 'after'}), 'FIELD_ROUTER_RUNTIME_APPROVAL')
    pins = {name: approved_input(root, approvals[name]) for name in ('before', 'after')}
    receipts = {pin: read_runtime_receipt(path, pin, candidate, manifest_sha256) for path, pin in pins.values()}
    responses = [row['wire'] for row in samples if row['wire']['status'] is not None]
    periods = bind_runtime_wires(responses, [approvals['instance']], receipts, 'dex-router', clock)
    require({pin for _, pin in pins.values()} == {periods[0][name + '_sha256'] for name in ('before', 'after')},
            'FIELD_ROUTER_RUNTIME_PIN')
    runtime = receipts[pins['before'][1]]
    require(all(instance_key(runtime) != process and socket_key(runtime) != socket for process, socket in parser_instances),
            'FIELD_ROUTER_RUNTIME_REUSED')
    accepted = bool(responses) and all(ACCEPTED_SOCKET_FIELDS <= wire.keys() for wire in responses)
    return (dict(periods[0], router_accepted_sockets_verified=accepted),
            tuple(receipts[pins[name][1]] for name in ('before', 'after')))


def match_anchors(samples, policy, capture, report, checkpoints, sides):
    lower, upper = sampler_origin(capture, sides)
    event = capture['event']
    armed_at = lower + event['armed_ms'] * NS_PER_MS
    ack_latest = upper + (event['acknowledged_ms'] + 1) * NS_PER_MS
    before_return = lower + report['old_return']['started_ms'] * NS_PER_MS
    after_return = upper + (report['old_return']['finished_ms'] + 1) * NS_PER_MS
    windows = {'old': (0, armed_at), 'new': (ack_latest, before_return),
               'continued': (after_return, (1 << 64) * NS_PER_MS)}
    points, matched = checkpoints['checkpoints'], {}
    for phase in ANCHORS:
        owner = 'old' if phase == 'old' else 'new'
        point = points[phase]
        reference = snapshot_key(point['reference'])
        status = capture[owner]['samples'][point['matched_sample_index']]['status']
        owner_start, owner_end = observation_bounds(status, sides[owner]['clock_uncertainty_ms'])
        concrete = CaptureReader(sides[owner]['clock_uncertainty_ms']).read(
            status, {'path': '/internal/chains/' + policy['chain_key'] + '/status'})
        require(isinstance(concrete, dict) and 'history_gaps' in concrete, 'FIELD_ROUTER_OWNER_HISTORY_MISSING')
        expected_gaps = checked_gaps(concrete['history_gaps'], parser=True)
        expected_archive = checked_history_gap_archive(concrete, policy['chain_key'])
        start, end = windows[phase]
        candidates = []
        for index, row in enumerate(samples):
            if (row.get('key') == reference and row['offset'] == point['next_offset']
                    and start <= row['started'] and row['ended'] <= end):
                distance = max(owner_end, row['ended']) - min(owner_start, row['started'])
                if distance <= policy['max_reference_lag_ms'] * NS_PER_MS:
                    require(row['gaps'] == expected_gaps and row.get('gap_archive') == expected_archive,
                            'FIELD_ROUTER_HISTORY_MISMATCH')
                    candidates.append(index)
        require(bool(candidates), 'FIELD_ROUTER_MISSING_' + phase.upper())
        matched[phase] = candidates[-1] if phase == 'old' else candidates[0]
    recovery = (samples[matched['new']]['ended'] - armed_at + NS_PER_MS - 1) // NS_PER_MS
    require(recovery <= policy['max_recovery_ms'], 'FIELD_ROUTER_RECOVERY_BUDGET')
    return matched, recovery


def verify_coverage(samples, matched, units, policy, sides):
    units_by_key = {snapshot_key(row['reference']): row for row in units}
    start, end = matched['old'], matched['continued']
    previous_ready = None
    for index, row in enumerate(samples[start:], start):
        if start < index <= end:
            previous = samples[index - 1]
            gap = row['started'] - previous['started'] + 2 * policy['clock_uncertainty_ms'] * NS_PER_MS
            require(gap <= policy['max_sample_gap_ms'] * NS_PER_MS, 'FIELD_ROUTER_COVERAGE_GAP')
        if not row['ready']:
            continue
        reference, cursor = row['reference'], row['offset']
        seq = reference['journal_seq']
        if previous_ready is not None:
            previous_seq, previous_cursor, previous_key = previous_ready
            require((seq > previous_seq and cursor > previous_cursor)
                    or (seq, cursor, row['key']) == (previous_seq, previous_cursor, previous_key),
                    'FIELD_ROUTER_REFERENCE_REGRESSION')
        previous_ready = seq, cursor, row['key']
        if index <= end:
            unit = units_by_key.get(row['key'])
            require(unit is not None and unit['next_offset'] == cursor, 'FIELD_ROUTER_UNWITNESSED_READY_REFERENCE')
            side = sides['old'] if reference['writer_epoch'] == units[0]['reference']['writer_epoch'] else sides['new']
            timestamp = reference['block']['timestamp_ms'] * NS_PER_MS
            require(timestamp - side['max_future_skew_ms'] * NS_PER_MS <= row['started']
                    and row['ended'] <= timestamp + side['max_state_age_ms'] * NS_PER_MS,
                    'FIELD_ROUTER_READY_STATE_AGE')
    return {state: sum(row['result'] == state for row in samples[start:end + 1])
            for state in ('READY', 'NOT_READY', 'UNAVAILABLE')}


def verify_router_consumption(approval_path, approval_sha256, capture, parser_release, units, sides, candidate,
                              parser_instances):
    return replay_router_consumption(approval_path, approval_sha256, capture, parser_release, units, sides, candidate,
                                     parser_instances)[0]


def replay_router_consumption(approval_path, approval_sha256, capture, parser_release, units, sides, candidate,
                              parser_instances):
    report = parser_release['observation']
    journal = parser_release['writer_journal_interval']
    checkpoints = parser_release['writer_checkpoints']
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True
            and journal.get('writer_journal_verified') is True and uint(journal.get('post_return_units'), 1),
            'FIELD_ROUTER_REQUIRES_COMMITTED_JOURNAL')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == parser_release['manifest_sha256']
            and approval['parser_capture_sha256'] == parser_release['capture_sha256']
            and approval['parser_release_approval_sha256'] == parser_release['approval_sha256']
            and approval['writer_checkpoint_approval_sha256'] == checkpoints['approval_sha256']
            and approval['writer_journal_approval_sha256'] == journal['approval_sha256']
            and approval['event_id'] == report['event_id'] and approval['nonce'] == capture['event']['nonce'],
            'FIELD_ROUTER_APPROVAL')
    root = approval_path.parent
    policy_path, policy_sha256 = approved_input(root, approval['policy'])
    policy = validate_router_policy(pinned_json(policy_path, policy_sha256, MAX_POLICY_BYTES))
    require(policy['chain_key'] == report['chain_key'], 'FIELD_ROUTER_APPROVED_CHAIN')
    source_path, source_sha256 = approved_input(root, approval['capture'])
    observed = pinned_json(source_path, source_sha256, MAX_CAPTURE_BYTES)
    old = checkpoints['checkpoints']['old']
    samples = read_router_samples(observed, policy, policy_sha256, sides, old['topic_sha256'], old['topic_id'])
    period, receipts = bind_router_runtime(root, approval['runtime'], samples, candidate, approval['manifest_sha256'],
                                           policy['clock_uncertainty_ms'], parser_instances)
    matched, recovery = match_anchors(samples, policy, capture, report, checkpoints, sides)
    outcomes = verify_coverage(samples, matched, units, policy, sides)
    corridor = samples[matched['old']:matched['continued'] + 1]
    native = all(row['topic_id'] == old['topic_id'] for row in corridor if row['ready'])
    result = dict(version=1, scope=SCOPE, approval_sha256=approval_sha256, router_consumption_verified=True,
                  router_native_topic_identity_verified=native,
                  router_accepted_sockets_verified=period['router_accepted_sockets_verified'],
                  capture_sha256=source_sha256, policy_sha256=policy_sha256, evidence_interval_sha256=journal['evidence_sha256'],
                  runtime=period, matching_sample_indices=matched, recovery_upper_ms=recovery, observed_samples=outcomes,
                  kafka_topic_id=old['topic_id'] if native else None,
                  kafka_topic_sha256=old['topic_sha256'],
                  checkpoints={
                      phase: dict(reference=checkpoints['checkpoints'][phase]['reference'],
                                  next_offset=checkpoints['checkpoints'][phase]['next_offset'],
                                  unit_sha256=checkpoints['checkpoints'][phase]['unit_sha256'],
                                  unit_kind=checkpoints['checkpoints'][phase]['unit_kind'],
                                  history_gaps=samples[matched[phase]]['gaps'])
                      for phase in ANCHORS
                  })
    for phase in ANCHORS:
        archive = samples[matched[phase]].get('gap_archive')
        if archive is not None:
            result['checkpoints'][phase]['history_gap_archive'] = archive
    return result, corridor, receipts
