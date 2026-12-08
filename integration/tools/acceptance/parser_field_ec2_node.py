"""Bind observed EC2 instance stop and start to an approved Parser takeover."""

import re
from pathlib import Path

from parser_ec2_node_evidence import describe_nodes, lifecycle_actions
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS, sampler_origin
from parser_field_placement import runtime_period_for_wire
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


SCOPE = 'FIELD_EC2_NODE_STOP_START'
PHASE_STATES = {'before': 'running', 'stopped': 'stopped', 'held': 'stopped', 'resumed': 'running'}
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'capture_sha256', 'placement_approval_sha256',
                   'writer_journal_approval_sha256', 'event_id', 'nonce', 'chain_key', 'cluster_id', 'account_id',
                   'observer_clock_uncertainty_ms', 'phases', 'audit'}
RAW_FIELDS = {'version', 'scope', 'event_id', 'nonce', 'response'}
EC2_PROVIDER_ID = re.compile(r'aws:///([a-z0-9-]+)/((?:i-)(?:[0-9a-f]{8}|[0-9a-f]{17}))')
MAX_DESCRIBE_BYTES = 2 << 20
MAX_AUDIT_BYTES = 32 << 20


def target_instances(placement):
    provider_ids = placement['provider_ids']
    region = placement['domains']['old']['region']
    require(fields(provider_ids, {'old', 'new'}) and placement['domains']['new']['region'] == region,
            'FIELD_EC2_NODE_PROVIDER_IDS')
    targets = {}
    for role in ('old', 'new'):
        match = EC2_PROVIDER_ID.fullmatch(provider_ids[role]) if isinstance(provider_ids[role], str) else None
        require(match is not None and match[1].startswith(region), 'FIELD_EC2_NODE_PROVIDER_IDS')
        targets[role] = match.groups()
    require(targets['old'][0] != targets['new'][0] and targets['old'][1] != targets['new'][1],
            'FIELD_EC2_NODE_PROVIDER_IDS')
    return region, targets


def read_provider_input(root, pin, approval, scope, window_name, limit):
    require(fields(pin, {'path', 'sha256'}) and isinstance(pin['path'], str) and bool(pin['path'])
            and digest(pin['sha256']), 'FIELD_EC2_NODE_INPUT')
    raw = pinned_json(root / pin['path'], pin['sha256'], limit)
    require(fields(raw, RAW_FIELDS | {window_name}) and uint(raw['version'], 1, 1) and raw['scope'] == scope
            and raw['event_id'] == approval['event_id'] and raw['nonce'] == approval['nonce'],
            'FIELD_EC2_NODE_INPUT_IDENTITY')
    window = raw[window_name]
    require(isinstance(window, list) and len(window) == 2 and uint(window[0], 1)
            and uint(window[1], window[0]), 'FIELD_EC2_NODE_CLOCK')
    return raw['response'], window


def bind_old_return(capture, sides, placement, old_periods, runtime_receipts, resumed_addresses):
    clock = sides['old']['clock_uncertainty_ms']
    initial = runtime_period_for_wire(old_periods, capture['old']['opening']['config'], clock)
    returned = None
    for wire in capture['old_return'].values():
        require(wire is not None and wire.get('tls_peer_ip') in resumed_addresses, 'FIELD_EC2_NODE_RETURN_ADDRESS')
        period = runtime_period_for_wire(old_periods, wire, clock)
        require(returned is None or returned == period, 'FIELD_EC2_NODE_RETURN_RUNTIME')
        returned = period
    require(returned is not None and initial['before_sha256'] == placement['runtime_receipt_sha256']['old'],
            'FIELD_EC2_NODE_RETURN_RUNTIME')
    first_boot = runtime_receipts[initial['before_sha256']]['process']['boot_id']
    returned_boot = runtime_receipts[returned['before_sha256']]['process']['boot_id']
    require(first_boot != returned_boot, 'FIELD_EC2_NODE_RETURN_BOOT')
    return returned['before_sha256']


def verify_windows(times, audit_window, actions, capture, report, sides, uncertainty):
    event = capture['event']
    armed, ack = event['armed_ms'], event['acknowledged_ms']
    sample = next(((index, row) for index, row in enumerate(report['observations']['new']['samples'])
                   if index and row['started_ms'] >= ack and row['result'] == 'QUALIFIED'), None)
    require(sample is not None, 'FIELD_EC2_NODE_NEW_OWNER_UNWITNESSED')
    index, qualified = sample
    finished = qualified['started_ms'] + qualified['sample_elapsed_ms']
    returned = report['old_return']['started_ms']
    lower, upper = sampler_origin(capture, sides)
    before, stopped, held, resumed = (times[name] for name in PHASE_STATES)
    require(before[0] - uncertainty >= upper + (armed + 1) * NS_PER_MS
            and stopped[1] + uncertainty <= lower + ack * NS_PER_MS
            and held[0] - uncertainty >= upper + (finished + 1) * NS_PER_MS
            and resumed[1] + uncertainty <= lower + returned * NS_PER_MS,
            'FIELD_EC2_NODE_TAKEOVER_CLOCK')
    require(audit_window[0] <= before[0] - uncertainty and resumed[1] + uncertainty <= audit_window[1],
            'FIELD_EC2_NODE_AUDIT_COVERAGE')
    # CloudTrail records whole-second timestamps. Compare their whole possible
    # interval rather than claiming a sub-second order from the displayed time.
    stop, start = (actions[name]['unix_ns'] for name in ('stop', 'start'))
    second = 1000 * NS_PER_MS
    require(before[1] + uncertainty <= stop - uncertainty
            and stop + second + uncertainty <= stopped[0] - uncertainty
            and stopped[1] + uncertainty <= held[0] - uncertainty
            and held[1] + uncertainty <= start - uncertainty
            and start + second + uncertainty <= resumed[0] - uncertainty, 'FIELD_EC2_NODE_ACTION_CLOCK')
    for old_sample in capture['old']['samples']:
        for key in ('status', 'status_after'):
            wire = old_sample[key]
            if wire is not None and wire['status'] is not None:
                request_lower = lower + wire['started_ms'] * NS_PER_MS
                response_upper = upper + (wire['finished_ms'] + 1) * NS_PER_MS
                require(request_lower < stopped[1] + uncertainty or response_upper > held[0] - uncertainty,
                        'FIELD_EC2_NODE_OLD_RESPONDED_WHILE_STOPPED')
    return index


def verify_ec2_node_fault(approval_path, approval_sha256, capture, report, manifest_sha256, capture_sha256, sides,
                          placement, writer_journal, old_periods, runtime_receipts):
    require(report['scope'] == 'FIELD' and report['field_release_verified'] is True
            and report['serving_observation_verdict'] == 'PASS' and report['old_read_rejection_verified'] is True,
            'FIELD_EC2_NODE_REQUIRES_BOUND_TAKEOVER')
    require(placement['version'] == 2 and placement['parser_placement_verified'] is True
            and placement['parser_kv_mount_verified'] is True
            and writer_journal.get('writer_journal_verified') is True
            and uint(writer_journal.get('post_return_units'), 1), 'FIELD_EC2_NODE_REQUIRES_PLACEMENT_AND_JOURNAL')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    event = capture['event']
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == manifest_sha256 and approval['capture_sha256'] == capture_sha256
            and approval['placement_approval_sha256'] == placement['approval_sha256']
            and approval['writer_journal_approval_sha256'] == writer_journal['approval_sha256']
            and approval['event_id'] == report['event_id'] and approval['nonce'] == event['nonce']
            and approval['chain_key'] == report['chain_key'] and approval['cluster_id'] == placement['cluster_id']
            and matches(r'[0-9]{12}', approval['account_id'])
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and fields(approval['phases'], PHASE_STATES.keys()), 'FIELD_EC2_NODE_APPROVAL')
    region, targets = target_instances(placement)
    root = approval_path.parent
    addresses, times, hashes = {}, {}, {}
    for phase, state in PHASE_STATES.items():
        pin = approval['phases'][phase]
        raw, times[phase] = read_provider_input(root, pin, approval, 'AWS_EC2_DESCRIBE_INSTANCES',
                                                'observation_unix_ns', MAX_DESCRIBE_BYTES)
        require(pin['sha256'] not in hashes.values(), 'FIELD_EC2_NODE_DUPLICATE_PHASE')
        hashes[phase] = pin['sha256']
        addresses[phase] = describe_nodes(raw, approval['account_id'], targets, old_state=state)
    require(event['receipt'] is not None and hashes['stopped'] == event['receipt']['fault_evidence_sha256'],
            'FIELD_EC2_NODE_ACK_BINDING')
    raw_audit, audit_window = read_provider_input(root, approval['audit'], approval, 'AWS_CLOUDTRAIL_MANAGEMENT_AUDIT',
                                                  'covered_unix_ns', MAX_AUDIT_BYTES)
    actions = lifecycle_actions(raw_audit, approval['account_id'], region, targets, covered_unix_ns=audit_window)
    uncertainty = approval['observer_clock_uncertainty_ms'] * NS_PER_MS
    qualified = verify_windows(times, audit_window, actions, capture, report, sides, uncertainty)
    require(all(placement['pod_ips'][role] in addresses['before'][role] for role in ('old', 'new')),
            'FIELD_EC2_NODE_PREFLIGHT_ADDRESS')
    sample = capture['new']['samples'][qualified]
    require(all(sample[key] is not None and sample[key].get('tls_peer_ip') in addresses['held']['new']
                for key in ('status', 'status_after')), 'FIELD_EC2_NODE_SURVIVOR_ADDRESS')
    returned = bind_old_return(capture, sides, placement, old_periods, runtime_receipts, addresses['resumed']['old'])
    return dict(version=1, scope=SCOPE, approval_sha256=approval_sha256, node_fault_execution_verified=True,
                faulted_instance_id=targets['old'][1], survivor_instance_id=targets['new'][1], region=region,
                observation_unix_ns=times, receipt_sha256=hashes, audit_sha256=approval['audit']['sha256'],
                actions=actions, returned_runtime_receipt_sha256=returned)
