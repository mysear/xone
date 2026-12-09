"""Reverify observed Parser and Router capacity during a proven zonal disruption."""

from pathlib import Path

from parser_cgroup_capacity import verify_cgroup_capacity
from parser_field_capacity_workload import verify_capacity_workload
from parser_field_evidence import digest, fields, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_router import observation_bounds
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_field_writer import matched_sample, read_checkpoint


SCOPE = 'FIELD_PARSER_ISOLATED_WORKLOAD_CAPACITY'
ROLES = ('parser', 'router')
TIP_NAMES = ('opening', 'closing')
APPROVAL_FIELDS = {'version', 'scope', 'manifest_sha256', 'capture_sha256', 'release_approval_sha256',
                   'zone_approval_sha256', 'router_approval_sha256', 'writer_journal_approval_sha256',
                   'event_id', 'nonce', 'observer_clock_uncertainty_ms', 'max_parser_tip_distance_ms',
                   'workload', 'tips', 'resources'}


def read_tips(approval, approval_path, writer, capture, sides, report):
    require(fields(approval['tips'], set(TIP_NAMES)), 'FIELD_CAPACITY_TIP_PINS')
    new = writer['checkpoints']['new']
    clock = approval['observer_clock_uncertainty_ms']
    instances = {}
    for name, pin in approval['tips'].items():
        require(fields(pin, {'path', 'sha256'}) and digest(pin['sha256']), 'FIELD_CAPACITY_TIP_PINS')
        instances[name] = dict(pin, holder_sha256=new['holder_sha256'])
    require(instances['opening']['sha256'] != instances['closing']['sha256'], 'FIELD_CAPACITY_TIP_PINS')
    approved = dict(instances=instances, topic_id=new['topic_id'], topic_sha256=new['topic_sha256'],
                    observer_clock_uncertainty_ms=clock, max_sample_distance_ms=approval['max_parser_tip_distance_ms'])
    tips, parser_bounds, indices = {}, [], []
    for name in TIP_NAMES:
        checkpoint = read_checkpoint(approved, name, approval_path, require_tip=True)
        # The standard writer verifier matches the exact ref to a qualified new
        # owner witness before the old instance returns.
        index, _ = matched_sample('new', checkpoint, approved, capture, sides['new'], report,
                                  old_clock=sides['old']['clock_uncertainty_ms'])
        indices.append(index)
        sample = capture['new']['samples'][index]
        parser_bounds.extend(observation_bounds(sample[key], sides['new']['clock_uncertainty_ms'])
                             for key in ('status', 'status_after'))
        start, end = checkpoint['observation_unix_ms']
        tips[name] = dict(checkpoint, started=(start - clock) * NS_PER_MS, ended=(end + clock + 1) * NS_PER_MS)
    require(indices[0] < indices[1], 'FIELD_CAPACITY_PARSER_TIP_ORDER')
    return tips, parser_bounds


def containing_runtime_period(periods, window):
    start, end = window
    matching = [row for row in periods if row['opening_unix_ns'] <= start and end <= row['closing_unix_ns']]
    require(len(matching) == 1, 'FIELD_CAPACITY_PARSER_RUNTIME_WINDOW')
    return matching[0]


def read_resource(root, resource, candidate, manifest_sha256, expected, window, *, container_id):
    require(fields(resource, {'capture', 'policy'}), 'FIELD_CAPACITY_RESOURCE_INPUT')
    pin = resource['capture']
    require(fields(pin, {'path', 'sha256'}) and isinstance(pin['path'], str) and bool(pin['path'])
            and digest(pin['sha256']), 'FIELD_CAPACITY_RESOURCE_INPUT')
    return verify_cgroup_capacity(root / pin['path'], pin['sha256'], candidate, manifest_sha256, expected, window,
                                  resource['policy'], expected_container_id=container_id)


def verify_field_capacity(approval_path, approval_sha256, *, parser_release, candidate, capture, sides,
                          runtime_receipts, router_runtime_receipts, router_samples, journal_units):
    fault = parser_release['zone_fault']
    router = parser_release['router_consumption']
    journal = parser_release['writer_journal_interval']
    writer = parser_release['writer_checkpoints']
    report = parser_release['observation']
    require(fault['zone_fault_execution_verified'] is True and router['router_consumption_verified'] is True
            and router['router_native_topic_identity_verified'] is True and journal['writer_journal_verified'] is True
            and writer['version'] == journal['version'] == 2, 'FIELD_CAPACITY_REQUIRES_NATIVE_CONTINUITY')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and approval['manifest_sha256'] == parser_release['manifest_sha256']
            and approval['capture_sha256'] == parser_release['capture_sha256']
            and approval['release_approval_sha256'] == parser_release['approval_sha256']
            and approval['zone_approval_sha256'] == fault['approval_sha256']
            and approval['router_approval_sha256'] == router['approval_sha256']
            and approval['writer_journal_approval_sha256'] == journal['approval_sha256']
            and approval['event_id'] == report['event_id'] and approval['nonce'] == capture['event']['nonce']
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(approval['max_parser_tip_distance_ms'], 1, 3_600_000)
            and fields(approval['resources'], set(ROLES)), 'FIELD_CAPACITY_APPROVAL')
    tips, parser_bounds = read_tips(approval, approval_path, writer, capture, sides, report)
    new = writer['checkpoints']['new']
    workload = verify_capacity_workload(fault, router_samples, journal_units, approval['workload'],
                                        writer_epoch=new['reference']['writer_epoch'], topic_id=new['topic_id'], tips=tips)
    start, end = workload['workload_outer_interval_unix_ns']
    window = [min(start, *(row[0] for row in parser_bounds)), max(end, *(row[1] for row in parser_bounds))]
    isolation_start, isolation_end = workload['isolation_interval_unix_ns']
    require(isolation_start <= window[0] < window[1] <= isolation_end, 'FIELD_CAPACITY_PARSER_OUTSIDE_ISOLATION')
    period = router['runtime']
    require(period['opening_unix_ns'] <= window[0] and window[1] <= period['closing_unix_ns'],
            'FIELD_CAPACITY_ROUTER_RUNTIME_WINDOW')
    parser_period = containing_runtime_period(parser_release['instances']['new'], window)
    parser_before = parser_period['before_sha256']
    expected = dict(parser=(runtime_receipts[parser_before], runtime_receipts[parser_period['after_sha256']]),
                    router=router_runtime_receipts)
    placement = parser_release.get('placement', {})
    parser_container = None
    if (placement.get('parser_placement_verified') is True and placement.get('parser_kv_mount_verified') is True
            and placement['runtime_receipt_sha256']['new'] == parser_before):
        parser_container = placement.get('container_ids', {}).get('new')
    router_ids = {receipt.get('container_id') for receipt in router_runtime_receipts}
    router_container = next(iter(router_ids)) if len(router_ids) == 1 else None
    containers = dict(parser=parser_container, router=router_container)
    resources = {role: read_resource(approval_path.parent, approval['resources'][role], candidate,
                                     parser_release['manifest_sha256'], expected[role], window,
                                     container_id=containers[role]) for role in ROLES}
    for resource in resources.values():
        if resource['verdict'] != 'INCONCLUSIVE':
            first, last = resource['observed_interval_unix_ns']
            require(isolation_start <= first <= window[0] and window[1] <= last <= isolation_end,
                    'FIELD_CAPACITY_RESOURCE_OUTSIDE_ISOLATION')
    verdicts = {workload['verdict'], *(result['verdict'] for result in resources.values())}
    verdict = 'FAIL' if 'FAIL' in verdicts else 'PASS' if verdicts == {'PASS'} else 'INCONCLUSIVE'
    return dict(version=1, scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256,
                manifest_sha256=parser_release['manifest_sha256'], event_id=approval['event_id'], nonce=approval['nonce'],
                chain_key=report['chain_key'], native_event_id=fault['native_event_id'], workload=workload,
                resource_interval_unix_ns=window, resources=resources)
