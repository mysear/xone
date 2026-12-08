"""Derive stage-one field coverage from reports replayed in the same process."""

from parser_field_capacity import SCOPE as CAPACITY_SCOPE
from parser_field_capacity_workload import SCOPE as WORKLOAD_SCOPE
from parser_field_dependencies import SCOPE as DEPENDENCIES_SCOPE
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_operational import FAULT_MODES, SCOPE as OPERATIONAL_SCOPE, identifier
from parser_field_slo import SCOPE as SLO_SCOPE, WINDOW_FIELDS, launch_targets


SCOPE = 'STAGE1_FIELD_PARSER_EVIDENCE'
TIME_FIELDS = {'start_unix_ms', 'end_unix_ms'}
ROUTER_ANCHORS = ('old', 'new', 'continued')
DEPENDENCY_CHECKS = {
    'probe_success', 'sufficient_paired_samples', 'covered_window', 'sample_gaps_met', 'probe_elapsed_met',
    'paired_skew_met', 'postgres_projected_journal_progress', 'isr_headroom_met', 'approved_min_isr_met',
    'connection_headroom_met', 'synchronous_standbys_met', 'sync_flush_lag_met',
}
UNPROVEN_DESIGN_SCOPES = (
    'per_chain_owner_and_router_replica_placement_across_independent_failure_domains',
    'kafka_broker_and_kraft_controller_failure_domains_and_failover',
    'postgres_primary_failover_and_backup_recovery',
    'independent_chain_source_failure_domains_and_recovery',
    'checkpoint_archive_independent_failure_domain_placement',
    'process_exit_and_local_disk_failure_beyond_observed_suspend_and_volume_detach',
    'availability_zone_loss_beyond_the_observed_approved_vpc_network_isolation',
)
ARCHIVE_ISOLATION_SCOPE = 'checkpoint_archive_recovery_during_observed_isolation'


def binding_status(report, scope, manifest, targets):
    if report is None:
        return 'NOT_EVALUATED'
    if (not isinstance(report, dict) or report.get('scope') != scope or report.get('manifest_sha256') != manifest
            or report.get('targets_sha256') != targets or not digest(report.get('approval_sha256'))
            or report.get('verdict') not in ('PASS', 'FAIL', 'INCONCLUSIVE')):
        return 'INVALID_ARTIFACT'
    return report['verdict']


def approved_times(window, expected=TIME_FIELDS):
    return (fields(window, expected) and uint(window['start_unix_ms'], 1)
            and uint(window['end_unix_ms'], window['start_unix_ms'] + 1))


def contains_window(outer, inner):
    return outer['start_unix_ms'] <= inner['start_unix_ms'] < inner['end_unix_ms'] <= outer['end_unix_ms']


def no_false_ready(counts):
    return isinstance(counts, dict) and uint(counts.get('FALSE_READY'), 0, 0)


def scoped_verdict(binding, qualified, observed_false_ready=False):
    if binding in ('NOT_EVALUATED', 'INVALID_ARTIFACT'):
        return binding
    if binding == 'FAIL' or observed_false_ready:
        return 'FAIL'
    return 'PASS' if binding == 'PASS' and qualified else 'INCONCLUSIVE'


def verify_steady_state(report, binding, targets):
    usable = binding not in ('NOT_EVALUATED', 'INVALID_ARTIFACT')
    rows = report.get('chains') if usable else None
    rows = rows if isinstance(rows, dict) else {}
    preflight = usable and uint(report.get('version'), 2, 2) and digest(report.get('preflight_sha256'))
    all_chains = rows.keys() == targets.keys() and report.get('missing_chains') == []
    approved = report.get('approved_window') if usable else None
    common = report.get('common_window') if usable else None
    common_verified = False
    if approved_times(approved, WINDOW_FIELDS) and approved_times(common) and contains_window(approved, common):
        overlap = common['end_unix_ms'] - common['start_unix_ms']
        common_verified = (uint(approved['min_common_overlap_ms'], 1, overlap)
                           and uint(report.get('common_observation_ms'), overlap, overlap))
    qualified = []
    false_ready = False
    for chain, row in rows.items():
        if not isinstance(row, dict):
            continue
        shared = row.get('common_window')
        whole_counts = row.get('counts')
        shared_counts = shared.get('counts') if isinstance(shared, dict) else None
        false_ready |= any(isinstance(counts, dict) and uint(counts.get('FALSE_READY'), 1)
                           for counts in (whole_counts, shared_counts))
        if (common_verified and chain in targets and row.get('verdict') == 'PASS'
                and isinstance(shared, dict) and shared.get('verdict') == 'PASS'
                and no_false_ready(whole_counts) and no_false_ready(shared_counts)
                and uint(shared.get('required_qualified_samples'), 1)
                and uint(shared_counts.get('QUALIFIED'), shared['required_qualified_samples'])
                and uint(row.get('coverage_start_unix_ms'), 1, common['start_unix_ms'])
                and uint(row.get('coverage_end_unix_ms'), common['end_unix_ms'])):
            qualified.append(chain)
    verdict = scoped_verdict(binding, preflight and all_chains and common_verified and len(qualified) == len(targets),
                             observed_false_ready=false_ready)
    return dict(verdict=verdict, verified_preflight=bool(preflight), qualified_chains=sorted(qualified),
                missing_chains=sorted(targets.keys() - set(qualified)), common_window=common if common_verified else None)


def approved_recovery(row, kind):
    limit = row.get(f'max_{kind}_ms')
    return uint(limit, 1) and uint(row.get(f'{kind}_upper_ms'), 1, limit)


def verified_router_handoff(handoff, chain_key):
    pins = {'approval_sha256', 'capture_sha256', 'evidence_interval_sha256', 'kafka_topic_sha256'}
    if (not fields(handoff, pins | {'kafka_topic_id', 'checkpoints'})
            or not all(digest(handoff[key]) for key in pins)
            or not matches(r'[0-9a-f]{32}', handoff['kafka_topic_id']) or handoff['kafka_topic_id'] == '0' * 32
            or not fields(handoff['checkpoints'], set(ROUTER_ANCHORS))):
        return False
    seqs, offsets, writers = [], [], []
    for name in ROUTER_ANCHORS:
        anchor = handoff['checkpoints'][name]
        if (not fields(anchor, {'reference', 'next_offset', 'history_gaps', 'unit_sha256', 'unit_kind'})
                or not uint(anchor['next_offset'], 1) or not digest(anchor['unit_sha256'])
                or anchor['unit_kind'] not in ('ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT', 'REORG_COMMIT')
                or not isinstance(anchor['history_gaps'], list) or not isinstance(anchor['reference'], dict)):
            return False
        ref = anchor['reference']
        block = ref.get('block')
        if (not isinstance(block, dict) or block.get('chain_key') != chain_key
                or not uint(ref.get('writer_epoch'), 1) or not uint(ref.get('journal_seq'), 1)):
            return False
        seqs.append(ref['journal_seq'])
        offsets.append(anchor['next_offset'])
        writers.append(ref['writer_epoch'])
    return seqs[0] < seqs[1] < seqs[2] and offsets[0] < offsets[1] < offsets[2] and writers[0] < writers[1] == writers[2]


def native_case(row, targets, window):
    if not isinstance(row, dict) or not isinstance(row.get('mode'), str) or row['mode'] not in FAULT_MODES:
        return False
    counts = row.get('sampled_false_ready')
    timing = row.get('observation_window')
    return (row.get('verdict') == 'PASS' and isinstance(row.get('chain_key'), str) and row['chain_key'] in targets
            and identifier(row.get('event_id')) and digest(row.get('capture_sha256'))
            and row.get('native_fault_scope') == FAULT_MODES[row['mode']][0] and digest(row.get('fault_approval_sha256'))
            and fields(counts, {'old', 'new'}) and all(uint(count, 0, 0) for count in counts.values())
            and uint(row.get('writer_post_return_units'), 1) and row.get('router_native_topic_identity_verified') is True
            and verified_router_handoff(row.get('router_handoff'), row['chain_key'])
            and all(approved_recovery(row, kind) for kind in ('parser_recovery', 'handoff', 'router_recovery'))
            and approved_times(window) and approved_times(timing) and contains_window(window, timing))


def ns_interval(value):
    return isinstance(value, list) and len(value) == 2 and uint(value[0], 1) and uint(value[1], value[0] + 1)


def exact_zone_workload(row, manifest):
    capacity, dependencies = (row.get(key) for key in ('isolated_workload_capacity', 'isolated_dependency_observation'))
    native_id = row.get('native_event_id')
    if not digest(native_id):
        return False
    for result, scope in ((capacity, CAPACITY_SCOPE), (dependencies, DEPENDENCIES_SCOPE)):
        if (not isinstance(result, dict) or result.get('scope') != scope or result.get('verdict') != 'PASS'
                or result.get('manifest_sha256') != manifest or result.get('native_event_id') != native_id
                or any(result.get(key) != row[key] for key in ('event_id', 'chain_key'))
                or not digest(result.get('approval_sha256'))):
            return False
    window = capacity.get('resource_interval_unix_ns')
    workload = capacity.get('workload')
    resources = capacity.get('resources')
    checks = dependencies.get('checks')
    handoff = row['router_handoff']
    if (not ns_interval(window) or window != dependencies.get('resource_interval_unix_ns')
            or not isinstance(workload, dict) or workload.get('scope') != WORKLOAD_SCOPE
            or workload.get('verdict') != 'PASS' or workload.get('capacity_workload_verified') is not True
            or workload.get('router_topic_id') != handoff['kafka_topic_id']
            or workload.get('writer_epoch') != handoff['checkpoints']['new']['reference']['writer_epoch']
            or not uint(workload.get('canonical_commits'), 1) or not fields(resources, {'parser', 'router'})
            or not all(isinstance(value, dict) and value.get('verdict') == 'PASS' for value in resources.values())
            or not isinstance(checks, dict) or not DEPENDENCY_CHECKS <= checks.keys()
            or not all(value is True for value in checks.values())):
        return False
    outer = workload.get('workload_outer_interval_unix_ns')
    isolated = workload.get('isolation_interval_unix_ns')
    case = row['observation_window']
    return (ns_interval(outer) and ns_interval(isolated)
            and case['start_unix_ms'] * NS_PER_MS <= isolated[0] <= window[0] <= outer[0]
            < outer[1] <= window[1] <= isolated[1] <= case['end_unix_ms'] * NS_PER_MS
            and uint(dependencies.get('complete_samples'), 2) and uint(dependencies.get('projected_journal_positions'), 2))


def approved_archive_recovery(row, manifest):
    archive = row.get('isolated_archive_recovery')
    isolated = row['isolated_workload_capacity']['workload']['isolation_interval_unix_ns']
    return (isinstance(archive, dict) and archive.get('scope') == 'FIELD_ROUTER_ARCHIVE_RECOVERY'
            and archive.get('verdict') == 'PASS' and archive.get('router_archive_recovery_verified') is True
            and archive.get('manifest_sha256') == manifest
            and all(archive.get(key) == row[key] for key in ('event_id', 'chain_key', 'native_event_id'))
            and archive.get('topic_id') == row['router_handoff']['kafka_topic_id']
            and all(digest(archive.get(key)) for key in ('approval_sha256', 'checkpoint_manifest_sha256',
                                                         'checkpoint_payload_sha256'))
            and ns_interval(archive.get('recovery_unix_ns'))
            and isolated[0] <= archive['recovery_unix_ns'][0] < archive['recovery_unix_ns'][1] <= isolated[1])


def verify_operational(report, binding, targets, manifest):
    usable = binding not in ('NOT_EVALUATED', 'INVALID_ARTIFACT')
    versioned = usable and uint(report.get('version'), 2, 2)
    rows = report.get('cases') if usable else None
    rows = rows if isinstance(rows, dict) else {}
    window = report.get('approved_window') if usable else None
    modes = {mode: [] for mode in FAULT_MODES}
    owners = {target['owner']: [] for target in targets.values()}
    router_handoffs = {}
    archive_recoveries = {}
    seen_captures, seen_events, seen_native_zones = set(), set(), set()
    duplicate_or_invalid = False
    false_ready = False
    failed_case = False
    for case, row in rows.items():
        if isinstance(row, dict):
            counts = row.get('sampled_false_ready')
            false_ready |= isinstance(counts, dict) and any(uint(count, 1) for count in counts.values())
            failed_case |= row.get('verdict') == 'FAIL'
        if not identifier(case) or not native_case(row, targets, window):
            duplicate_or_invalid = True
            continue
        capture, event, mode = (row[key] for key in ('capture_sha256', 'event_id', 'mode'))
        if capture in seen_captures or event in seen_events:
            duplicate_or_invalid = True
            continue
        seen_captures.add(capture)
        seen_events.add(event)
        if mode == 'zone_fault':
            if not exact_zone_workload(row, manifest):
                continue
            native_event = row['native_event_id']
            if native_event in seen_native_zones:
                duplicate_or_invalid = True
                continue
            seen_native_zones.add(native_event)
            if approved_archive_recovery(row, manifest):
                archive_recoveries[case] = row['isolated_archive_recovery']
        modes[mode].append(case)
        owners[targets[row['chain_key']]['owner']].append(case)
        if versioned:
            router_handoffs[case] = row['router_handoff']
    coverage = (versioned and bool(rows) and report.get('missing_cases') == [] and not duplicate_or_invalid
                and all(modes.values()) and all(owners.values()))
    verdict = scoped_verdict(binding, coverage, observed_false_ready=false_ready or failed_case)
    return dict(verdict=verdict, validated_campaign_v2=bool(versioned),
                fault_modes={mode: sorted(cases) for mode, cases in modes.items()},
                owner_runtimes={owner: sorted(cases) for owner, cases in owners.items()},
                missing_fault_modes=sorted(mode for mode, cases in modes.items() if not cases),
                missing_owner_runtimes=sorted(owner for owner, cases in owners.items() if not cases),
                router_handoffs=router_handoffs, archive_recoveries=archive_recoveries)


def verify_stage1_field(slo_report, operational_report, *, expected_manifest_sha256, expected_targets_sha256):
    """Consume verifier results only. This gate does not accept saved summaries as inputs."""
    targets, targets_sha256 = launch_targets()
    require(digest(expected_manifest_sha256) and expected_targets_sha256 == targets_sha256,
            'STAGE1_FIELD_CANDIDATE_AND_TARGETS')
    manifest = expected_manifest_sha256
    slo_binding = binding_status(slo_report, SLO_SCOPE, manifest, targets_sha256)
    operational_binding = binding_status(operational_report, OPERATIONAL_SCOPE, manifest, targets_sha256)
    steady = verify_steady_state(slo_report, slo_binding, targets)
    operational = verify_operational(operational_report, operational_binding, targets, manifest)
    verdicts = {steady['verdict'], operational['verdict']}
    verdict = next((value for value in ('FAIL', 'INVALID_ARTIFACT') if value in verdicts),
                   'PASS' if verdicts == {'PASS'} else 'INCONCLUSIVE')
    checks = dict(steady_state_slo=steady['verdict'] == 'PASS', operational_takeover_slo=operational['verdict'] == 'PASS')
    unproven = list(UNPROVEN_DESIGN_SCOPES)
    if not operational['archive_recoveries']:
        unproven.append(ARCHIVE_ISOLATION_SCOPE)
    return dict(version=1, scope=SCOPE, verdict=verdict, machine_checks_met=all(checks.values()),
                manifest_sha256=manifest, targets_sha256=targets_sha256, checks=checks,
                missing_checks=[name for name, checked in checks.items() if not checked],
                steady_state_slo=steady, operational_takeover_slo=operational,
                missing_fault_modes=operational['missing_fault_modes'],
                missing_owner_runtimes=operational['missing_owner_runtimes'],
                qualifying_zone_cases=operational['fault_modes']['zone_fault'],
                router_handoffs=operational['router_handoffs'],
                archive_recoveries=operational['archive_recoveries'], unproven_design_scopes=unproven)
