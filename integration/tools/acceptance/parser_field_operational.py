#!/usr/bin/env python3
"""Replay approved same-release Parser and Router field takeover cases."""

from pathlib import Path
from types import SimpleNamespace

from parser_build_manifest import read_build_manifest
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS, sampler_origin
from parser_field_release import verify_release
from parser_field_sampler import MAX_CAPTURE_BYTES, MAX_POLICY_BYTES, pinned_json
from parser_field_slo import launch_targets
from parser_field_takeover import elapsed, read_policies
from parser_field_zone import OUTAGE_SCOPE


SCOPE = 'FIELD_PARSER_OPERATIONAL_TAKEOVER_CAMPAIGN'
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'targets_sha256', 'window', 'cases'}
CASE_FIELDS = {'chain_key', 'event_id', 'mode', 'max_handoff_ms', 'max_router_recovery_ms', 'pins'}
BASE_PINS = {'policy', 'capture', 'approval'}
CONTINUATION_PINS = {'writer_checkpoints', 'writer_journal_interval', 'router_consumption'}
DEPENDENCY_RECOVERY_SCOPES = {
    'kafka_recovery': 'FIELD_PARSER_KAFKA_KRAFT_RECOVERY',
    'postgres_recovery': 'FIELD_PARSER_POSTGRES_RECOVERY',
}
CASE_INPUTS = {'old_policy', 'new_policy', 'runtime_receipts'}
FAULT_MODES = {
    'process_fault': ('FIELD_LINUX_PROCESS_SUSPEND', 'fault_execution_verified'),
    'ec2_node_fault': ('FIELD_EC2_NODE_STOP_START', 'node_fault_execution_verified'),
    'ebs_volume_fault': ('FIELD_EBS_VOLUME_DETACH_ATTACH', 'volume_fault_execution_verified'),
    'zone_fault': ('FIELD_AWS_FIS_AZ_NETWORK_ISOLATION', 'zone_fault_execution_verified'),
}
TERMINAL_FAULT_MODES = {
    'process_exit': ('FIELD_LINUX_PARSER_TERMINAL_EXIT', 'terminal_exit_verified'),
    'local_disk_fault': ('FIELD_LINUX_PARSER_BLOCK_IO_ERROR', 'block_io_fault_verified'),
}
ALL_FAULT_MODES = FAULT_MODES | TERMINAL_FAULT_MODES
FAULT_FAMILIES = {
    'process_exit': 'process_fault',
    'local_disk_fault': 'ebs_volume_fault',
}
MAX_CASES = 32
MAX_CASE_LIMIT_MS = 3_600_000
MAX_RECEIPTS = 64
MAX_INPUTS_BYTES = 512 << 10


def identifier(value):
    return matches(r'[A-Za-z0-9][A-Za-z0-9._-]{0,127}', value)


def native_fault_scope(mode, scope):
    return scope == ALL_FAULT_MODES[mode][0] or (mode == 'zone_fault' and scope == OUTAGE_SCOPE)


def validate_approval(approval, targets, manifest_sha256, targets_sha256):
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 2) and approval['scope'] == SCOPE,
            'FIELD_OPERATIONAL_APPROVAL')
    require(digest(manifest_sha256) and approval['manifest_sha256'] == manifest_sha256
            and digest(targets_sha256) and approval['targets_sha256'] == targets_sha256,
            'FIELD_OPERATIONAL_RELEASE_AND_TARGETS')
    window = approval['window']
    require(fields(window, {'start_unix_ms', 'end_unix_ms'}) and uint(window['start_unix_ms'], 1)
            and uint(window['end_unix_ms'], window['start_unix_ms'] + 1), 'FIELD_OPERATIONAL_WINDOW')
    cases = approval['cases']
    require(isinstance(cases, dict) and 1 <= len(cases) <= MAX_CASES, 'FIELD_OPERATIONAL_APPROVED_CASES')
    checks_parser_recovery = approval['version'] == 2
    case_fields = CASE_FIELDS | {'max_parser_recovery_ms'} if checks_parser_recovery else CASE_FIELDS
    events = set()
    captures = set()
    for name, case in cases.items():
        require(identifier(name) and fields(case, case_fields) and identifier(case['event_id'])
                and isinstance(case['mode'], str) and case['mode'] in ALL_FAULT_MODES
                and isinstance(case['chain_key'], str) and case['chain_key'] in targets
                and uint(case['max_handoff_ms'], 1, MAX_CASE_LIMIT_MS)
                and uint(case['max_router_recovery_ms'], 1, MAX_CASE_LIMIT_MS), 'FIELD_OPERATIONAL_CASE_POLICY')
        require((checks_parser_recovery and uint(case['max_parser_recovery_ms'], 1, MAX_CASE_LIMIT_MS))
                or (not checks_parser_recovery and case['mode'] in FAULT_MODES and case['mode'] != 'zone_fault'),
                'FIELD_OPERATIONAL_PARSER_RECOVERY_POLICY')
        pins = BASE_PINS | CONTINUATION_PINS | {case['mode']}
        if case['mode'] != 'process_fault':
            pins |= {'placement'}
        if checks_parser_recovery and isinstance(case['pins'], dict) and 'replica_placement' in case['pins']:
            pins |= {'placement', 'replica_placement'}
        if case['mode'] == 'zone_fault' and isinstance(case['pins'], dict) and 'capacity' in case['pins']:
            pins |= {'capacity'}
            if 'dependencies' in case['pins']:
                pins |= {'dependencies'}
        if case['mode'] == 'zone_fault' and isinstance(case['pins'], dict) and 'archive_recovery' in case['pins']:
            pins |= {'archive_recovery'}
        if checks_parser_recovery and isinstance(case['pins'], dict):
            optional = {'postgres_recovery'}
            if case['mode'] == 'zone_fault':
                optional.add('kafka_recovery')
            pins |= optional & case['pins'].keys()
        require(fields(case['pins'], pins) and all(digest(pin) for pin in case['pins'].values()),
                'FIELD_OPERATIONAL_CASE_PINS')
        require(case['event_id'] not in events and case['pins']['capture'] not in captures,
                'FIELD_OPERATIONAL_DUPLICATE_CASE')
        events.add(case['event_id'])
        captures.add(case['pins']['capture'])


def local_file(value):
    return isinstance(value, str) and 0 < len(value) <= 4096 and '\x00' not in value


def release_args(case, paths, base, manifest_path, manifest_sha256):
    pins = case['pins']
    require(fields(paths, pins.keys() | CASE_INPUTS)
            and all(local_file(paths[key]) for key in paths if key != 'runtime_receipts'),
            'FIELD_OPERATIONAL_CASE_INPUTS')
    receipts = paths['runtime_receipts']
    require(isinstance(receipts, list) and 1 <= len(receipts) <= MAX_RECEIPTS
            and all(isinstance(receipt, list) and len(receipt) == 2 and local_file(receipt[0]) and digest(receipt[1])
                    for receipt in receipts), 'FIELD_OPERATIONAL_RUNTIME_RECEIPTS')
    args = SimpleNamespace(mode='takeover', manifest=manifest_path, manifest_sha256=manifest_sha256,
                           old_policy=base / paths['old_policy'], new_policy=base / paths['new_policy'],
                           runtime_receipt=[(base / path, pin) for path, pin in receipts])
    for key in BASE_PINS:
        setattr(args, key, base / paths[key])
        setattr(args, key + '_sha256', pins[key])
    supplemental = {key: (base / paths[key], pins[key]) for key in pins.keys() - BASE_PINS}
    return args, supplemental


def capture_window(capture, sides, window):
    lower, upper = sampler_origin(capture, sides)
    first = min(elapsed(capture[role]['opening'])[0] for role in ('old', 'new'))
    last = max(elapsed(capture[role]['closing'])[1] for role in ('old', 'new'))
    started = (lower + first * NS_PER_MS) // NS_PER_MS
    finished = (upper + (last + 1) * NS_PER_MS) // NS_PER_MS
    require(window['start_unix_ms'] <= started <= finished <= window['end_unix_ms'],
            'FIELD_OPERATIONAL_CAPTURE_OUTSIDE_APPROVED_WINDOW')
    return dict(start_unix_ms=started, end_unix_ms=finished)


def resolution(report, case, counters):
    observed = report['serving_observation_verdict']
    if sum(counters.values()) > 0 or observed == 'FAIL':
        return 'FAIL', 'FIELD_OPERATIONAL_UNSAFE_SERVING'
    if observed != 'PASS' or report['old_read_rejection_verified'] is not True:
        return 'INCONCLUSIVE', 'FIELD_OPERATIONAL_HANDOFF_NOT_PROVEN'
    recovery_limit = case.get('max_parser_recovery_ms')
    if recovery_limit is not None and not uint(report['first_qualified_upper_ms'], 1, recovery_limit):
        return 'INCONCLUSIVE', 'FIELD_OPERATIONAL_PARSER_RECOVERY_BOUND'
    handoff = report['serving_handoff_upper_ms']
    if not uint(handoff, 1, case['max_handoff_ms']):
        return 'INCONCLUSIVE', 'FIELD_OPERATIONAL_HANDOFF_BOUND'
    return 'PASS', None


def verify_case(case, paths, base, target, window, manifest_path, manifest_sha256, *,
                journal_auditor=None, journal_timeout=120):
    args, supplemental = release_args(case, paths, base, manifest_path, manifest_sha256)
    args.source_evidence_bin = journal_auditor
    args.journal_audit_timeout = journal_timeout
    policy, sides = read_policies(args)
    require(policy['scope'] == 'FIELD' and policy['version'] == 2 and policy['event_id'] == case['event_id']
            and all(side['chain_key'] == case['chain_key'] and side['genesis_hash'] == target['genesis_hash']
                    for side in sides.values()), 'FIELD_OPERATIONAL_CASE_IDENTITY')
    # First establish the sampled behavior and bind it to the release. A failed
    # serving observation cannot qualify a native fault or Kafka/Router proof.
    bound = verify_release(args)
    report = bound['observation']
    require(bound['field_release_verified'] is True and bound['manifest_sha256'] == manifest_sha256
            and bound['capture_sha256'] == args.capture_sha256 and bound['approval_sha256'] == args.approval_sha256
            and report['scope'] == 'FIELD' and report['chain_key'] == case['chain_key']
            and report['event_id'] == case['event_id'], 'FIELD_OPERATIONAL_RELEASE_OBSERVATION')
    capture = pinned_json(args.capture, args.capture_sha256, 2 * MAX_CAPTURE_BYTES)
    counters = {role: report['observations'][role]['counts']['FALSE_READY'] for role in ('old', 'new')}
    verdict, reason = resolution(report, case, counters)
    result = dict(chain_key=case['chain_key'], event_id=case['event_id'], mode=case['mode'], verdict=verdict,
                  reason=reason, capture_sha256=args.capture_sha256, observation_window=capture_window(capture, sides, window),
                  sampled_false_ready=counters, handoff_upper_ms=report['serving_handoff_upper_ms'],
                  parser_accepted_sockets_verified=bound.get('parser_accepted_sockets_verified') is True,
                  max_handoff_ms=case['max_handoff_ms'], max_router_recovery_ms=case['max_router_recovery_ms'])
    if 'max_parser_recovery_ms' in case:
        result.update(parser_recovery_upper_ms=report['first_qualified_upper_ms'],
                      max_parser_recovery_ms=case['max_parser_recovery_ms'])
    event = capture['event']
    if verdict != 'PASS':
        return result, event['nonce'], set()
    release = verify_release(SimpleNamespace(**vars(args), **supplemental))
    mode = case['mode']
    _, verified = ALL_FAULT_MODES[mode]
    fault = release.get(mode)
    require(isinstance(fault, dict) and native_fault_scope(mode, fault.get('scope'))
            and fault.get('approval_sha256') == case['pins'][mode], 'FIELD_OPERATIONAL_NATIVE_FAULT_UNVERIFIED')
    if mode in TERMINAL_FAULT_MODES:
        require(fault.get('verdict') in ('PASS', 'INCONCLUSIVE', 'FAIL')
                and fault.get(verified) is (fault['verdict'] == 'PASS'), 'FIELD_OPERATIONAL_NATIVE_FAULT_UNVERIFIED')
        if fault['verdict'] != 'PASS':
            result.update(verdict=fault['verdict'], reason='FIELD_OPERATIONAL_TERMINAL_FAULT')
        result['terminal_fault'] = fault
    else:
        require(fault.get(verified) is True, 'FIELD_OPERATIONAL_NATIVE_FAULT_UNVERIFIED')
    writer = release['writer_checkpoints']
    interval = release['writer_journal_interval']
    router = release['router_consumption']
    require(writer['version'] == interval['version'] == 2 and writer['writer_checkpoint_evidence_verified'] is True
            and interval['writer_journal_verified'] is True and uint(interval['post_return_units'], 1)
            and router['router_consumption_verified'] is True, 'FIELD_OPERATIONAL_CONTINUATION_UNVERIFIED')
    recovery = router['recovery_upper_ms']
    require(uint(recovery, 1, MAX_CASE_LIMIT_MS), 'FIELD_OPERATIONAL_ROUTER_RECOVERY')
    if router['router_native_topic_identity_verified'] is not True:
        result.update(verdict='INCONCLUSIVE', reason='FIELD_OPERATIONAL_ROUTER_TOPIC_ID_UNPROVEN')
    elif recovery > case['max_router_recovery_ms']:
        result.update(verdict='INCONCLUSIVE', reason='FIELD_OPERATIONAL_ROUTER_BOUND')
    result.update(native_fault_scope=fault['scope'], fault_approval_sha256=fault['approval_sha256'],
                  writer_post_return_units=interval['post_return_units'], router_recovery_upper_ms=recovery,
                  raw_journal_units_verified=interval.get('raw_units_verified') is True,
                  raw_journal_unit_verifier_sha256=interval.get('raw_unit_verifier_sha256'),
                  router_native_topic_identity_verified=router['router_native_topic_identity_verified'],
                  router_accepted_sockets_verified=router.get('router_accepted_sockets_verified') is True,
                  router_handoff={key: router[key] for key in ('approval_sha256', 'capture_sha256',
                                                              'evidence_interval_sha256', 'kafka_topic_id',
                                                              'kafka_topic_sha256', 'checkpoints')})
    native_events = {action['event_id'] for action in fault.get('actions', {}).values()
                     if isinstance(action, dict) and identifier(action.get('event_id'))}
    if mode == 'zone_fault':
        event_id = fault.get('native_event_id')
        require(digest(event_id), 'FIELD_OPERATIONAL_ZONE_EVENT_UNVERIFIED')
        result['native_event_id'] = event_id
        if fault['scope'] == OUTAGE_SCOPE:
            native_events.add((event_id, case['chain_key']))
            result['observed_zone_outage'] = fault
        else:
            native_events.add(event_id)
    if 'capacity' in case['pins']:
        capacity = release.get('capacity')
        require(isinstance(capacity, dict) and capacity.get('approval_sha256') == case['pins']['capacity']
                and capacity.get('verdict') in ('PASS', 'INCONCLUSIVE', 'FAIL'), 'FIELD_OPERATIONAL_CAPACITY_UNVERIFIED')
        result['isolated_workload_capacity'] = capacity
        if capacity['verdict'] == 'FAIL' or (capacity['verdict'] == 'INCONCLUSIVE' and result['verdict'] == 'PASS'):
            result.update(verdict=capacity['verdict'], reason='FIELD_OPERATIONAL_CAPACITY')
    if 'dependencies' in case['pins']:
        dependencies = release.get('dependencies')
        require(isinstance(dependencies, dict) and dependencies.get('approval_sha256') == case['pins']['dependencies']
                and dependencies.get('verdict') in ('PASS', 'INCONCLUSIVE', 'FAIL'),
                'FIELD_OPERATIONAL_DEPENDENCIES_UNVERIFIED')
        result['isolated_dependency_observation'] = dependencies
        if dependencies['verdict'] == 'FAIL' or (dependencies['verdict'] == 'INCONCLUSIVE' and result['verdict'] == 'PASS'):
            result.update(verdict=dependencies['verdict'], reason='FIELD_OPERATIONAL_DEPENDENCIES')
    if 'archive_recovery' in case['pins']:
        archive = release.get('archive_recovery')
        require(isinstance(archive, dict) and archive.get('approval_sha256') == case['pins']['archive_recovery']
                and archive.get('verdict') in ('PASS', 'INCONCLUSIVE', 'FAIL'),
                'FIELD_OPERATIONAL_ARCHIVE_RECOVERY_UNVERIFIED')
        result['isolated_archive_recovery'] = archive
        if archive['verdict'] == 'FAIL' or (archive['verdict'] == 'INCONCLUSIVE' and result['verdict'] == 'PASS'):
            result.update(verdict=archive['verdict'], reason='FIELD_OPERATIONAL_ARCHIVE_RECOVERY')
    if 'replica_placement' in case['pins']:
        from parser_stage1_field_placement import SCOPE as REPLICA_PLACEMENT_SCOPE

        placement = release.get('replica_placement')
        require(isinstance(placement, dict) and placement.get('scope') == REPLICA_PLACEMENT_SCOPE
                and placement.get('approval_sha256') == case['pins']['replica_placement']
                and placement.get('parser_placement_approval_sha256') == case['pins']['placement'],
                'FIELD_OPERATIONAL_REPLICA_PLACEMENT_UNVERIFIED')
        result['replica_placement'] = placement
    for name, scope in DEPENDENCY_RECOVERY_SCOPES.items():
        if name not in case['pins']:
            continue
        recovery = release.get(name)
        require(isinstance(recovery, dict) and recovery.get('scope') == scope
                and recovery.get('approval_sha256') == case['pins'][name]
                and recovery.get('verdict') in ('PASS', 'INCONCLUSIVE', 'FAIL'),
                'FIELD_OPERATIONAL_DEPENDENCY_RECOVERY_UNVERIFIED')
        result[name] = recovery
        if recovery['verdict'] == 'FAIL':
            result.update(verdict='FAIL', reason='FIELD_OPERATIONAL_DEPENDENCY_RECOVERY')
    return result, event['nonce'], native_events


def verify_operational_campaign(approval_path, approval_sha256, inputs_path, manifest_path, *,
                                expected_manifest_sha256, expected_targets_sha256,
                                journal_auditor=None, journal_timeout=120):
    from launch_parser_windows import read_object

    approval_path, inputs_path, manifest_path = map(Path, (approval_path, inputs_path, manifest_path))
    targets, targets_sha256 = launch_targets()
    require(targets_sha256 == expected_targets_sha256, 'FIELD_OPERATIONAL_LAUNCH_TARGETS')
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    validate_approval(approval, targets, expected_manifest_sha256, targets_sha256)
    read_build_manifest(manifest_path, expected_manifest_sha256)
    inputs, _ = read_object(inputs_path, MAX_INPUTS_BYTES)
    approved_cases = approval['cases']
    require(inputs.keys() <= approved_cases.keys(), 'FIELD_OPERATIONAL_UNAPPROVED_CASE')
    cases = {}
    nonces = set()
    native_events = set()
    for name, case in sorted(approved_cases.items()):
        if name not in inputs:
            cases[name] = dict(chain_key=case['chain_key'], event_id=case['event_id'], mode=case['mode'],
                               verdict='INCONCLUSIVE', reason='FIELD_OPERATIONAL_CASE_MISSING')
            continue
        result, nonce, events = verify_case(case, inputs[name], inputs_path.parent, targets[case['chain_key']],
                                            approval['window'], manifest_path, expected_manifest_sha256,
                                            journal_auditor=journal_auditor, journal_timeout=journal_timeout)
        require((nonce is None or nonce not in nonces) and native_events.isdisjoint(events),
                'FIELD_OPERATIONAL_REUSED_FAULT_EVENT')
        if nonce is not None:
            nonces.add(nonce)
        native_events.update(events)
        cases[name] = result
    verdicts = {row['verdict'] for row in cases.values()}
    verdict = 'FAIL' if 'FAIL' in verdicts else 'PASS' if verdicts == {'PASS'} else 'INCONCLUSIVE'
    return dict(version=approval['version'], scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256,
                manifest_sha256=expected_manifest_sha256, targets_sha256=targets_sha256, approved_window=approval['window'],
                missing_cases=sorted(approved_cases.keys() - inputs.keys()), cases=cases)
