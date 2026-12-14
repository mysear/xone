"""Derive stage-one field coverage from reports replayed in the same process."""

from parser_field_capacity import SCOPE as CAPACITY_SCOPE
from parser_field_capacity_workload import SCOPE as WORKLOAD_SCOPE
from parser_field_dependencies import SCOPE as DEPENDENCIES_SCOPE
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_operational import (
    ALL_FAULT_MODES, DEPENDENCY_RECOVERY_SCOPES, FAULT_FAMILIES, FAULT_MODES,
    SCOPE as OPERATIONAL_SCOPE, TERMINAL_FAULT_MODES, identifier, native_fault_scope,
)
from parser_field_slo import SCOPE as SLO_SCOPE, WINDOW_FIELDS, launch_targets
from parser_field_zone import OUTAGE_SCOPE
from parser_s3_archive_evidence import MAX_OBJECT_BYTES, PROVIDER_SCOPE, REGION, REQUEST_ID, SHARD_BYTES, STORAGE_CLASSES
from parser_stage1_field_placement import DESIGN_SCOPE as REPLICA_DESIGN_SCOPE, SCOPE as REPLICA_PLACEMENT_SCOPE
from parser_stage1_field_sources import DESIGN_SCOPE as SOURCE_DESIGN_SCOPE, SCOPE as SOURCE_SCOPE


SCOPE = 'STAGE1_FIELD_PARSER_EVIDENCE'
TIME_FIELDS = {'start_unix_ms', 'end_unix_ms'}
ROUTER_ANCHORS = ('old', 'new', 'continued')
ROUTER_ANCHOR_FIELDS = {'reference', 'next_offset', 'history_gaps', 'unit_sha256', 'unit_kind'}
SOURCE_APPROVAL_FIELDS = {'owner_operators', 'witness_operator', 'witness_url_sha256'}
# Operator labels must match the SLO policy and native EVM/Solana transition approvals.
SOURCE_OPERATOR = r'[a-z0-9][a-z0-9._-]{0,127}'
DEPENDENCY_CHECKS = {
    'probe_success', 'sufficient_paired_samples', 'covered_window', 'sample_gaps_met', 'probe_elapsed_met',
    'paired_skew_met', 'postgres_projected_journal_progress', 'isr_headroom_met', 'approved_min_isr_met',
    'connection_headroom_met', 'synchronous_standbys_met', 'sync_flush_lag_met',
}
ARCHIVE_ISOLATION_SCOPE = 'checkpoint_archive_recovery_during_observed_isolation'
ARCHIVE_PLACEMENT_SCOPE = 'checkpoint_archive_independent_failure_domain_placement'
TERMINAL_FAILURE_SCOPE = 'process_exit_and_local_disk_failure_beyond_observed_suspend_and_volume_detach'
ZONE_OUTAGE_SCOPE = 'availability_zone_loss_beyond_the_observed_approved_vpc_network_isolation'
DEPENDENCY_DESIGN_SCOPES = {
    'kafka_recovery': 'kafka_broker_and_kraft_controller_failure_domains_and_failover',
    'postgres_recovery': 'postgres_primary_failover_and_backup_recovery',
}
DESIGN_SCOPE_INPUTS = {
    REPLICA_DESIGN_SCOPE: (
        'Per-chain Parser owner and standby plus independently consuming Router replica inventories, '
        'bound to their effective candidate runtimes, state storage, physical domains, and journal consumption.'
    ),
    DEPENDENCY_DESIGN_SCOPES['kafka_recovery']: (
        'Broker and controller membership and placement, independent native failure and leadership observations, '
        'and exact same-topic committed journal continuity after failover.'
    ),
    DEPENDENCY_DESIGN_SCOPES['postgres_recovery']: (
        'Primary and replica placement, observed promotion on the expected PostgreSQL system, '
        'and independent backup restore verification including owner fencing and durable journal floors.'
    ),
    SOURCE_DESIGN_SCOPE: (
        'Independently approved endpoint topology and same-release native primary-to-backup transitions '
        'for all launch chains, with both operators covered by each steady-state policy and a distinct witness.'
    ),
    ARCHIVE_PLACEMENT_SCOPE: (
        'Provider-backed archive placement and actual Router archive request identity matched to the '
        'same checkpoint digests and recovered journal position.'
    ),
    TERMINAL_FAILURE_SCOPE: (
        'Observed process exit and storage I/O failure with an independently placed replacement, old writer '
        'fencing, and exact Parser and Router recovery.'
    ),
    ZONE_OUTAGE_SCOPE: (
        'Independent evidence of the affected zone and dependencies, unavailable targets and continued '
        'serving and committed progression from a surviving zone.'
    ),
    ARCHIVE_ISOLATION_SCOPE: (
        'Candidate Router checkpoint recovery with exact archive and journal bindings within the '
        'independently verified isolation interval.'
    ),
}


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
    socket_bound = set()
    qualified = []
    false_ready = False
    for chain, row in rows.items():
        if not isinstance(row, dict):
            continue
        if row.get('parser_accepted_sockets_verified') is True:
            socket_bound.add(chain)
        shared = row.get('common_window')
        whole_counts = row.get('counts')
        shared_counts = shared.get('counts') if isinstance(shared, dict) else None
        false_ready |= any(isinstance(counts, dict) and uint(counts.get('FALSE_READY'), 1)
                           for counts in (whole_counts, shared_counts))
        if (common_verified and chain in targets and chain in socket_bound and row.get('verdict') == 'PASS'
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
                missing_chains=sorted(targets.keys() - set(qualified)),
                missing_parser_socket_binding_chains=sorted(targets.keys() - socket_bound),
                common_window=common if common_verified else None)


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
        with_archive = isinstance(anchor, dict) and 'history_gap_archive' in anchor
        expected = ROUTER_ANCHOR_FIELDS | {'history_gap_archive'} if with_archive else ROUTER_ANCHOR_FIELDS
        if (not fields(anchor, expected)
                or not uint(anchor['next_offset'], 1) or not digest(anchor['unit_sha256'])
                or anchor['unit_kind'] not in ('ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT', 'REORG_COMMIT')
                or not isinstance(anchor['history_gaps'], list) or not isinstance(anchor['reference'], dict)):
            return False
        if with_archive:
            archive = anchor['history_gap_archive']
            if (not chain_key.startswith('solana:') or not fields(archive, {'through', 'sha256'})
                    or not uint(archive['through'], 1) or not digest(archive['sha256'])):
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
    if not isinstance(row, dict) or not isinstance(row.get('mode'), str) or row['mode'] not in ALL_FAULT_MODES:
        return False
    counts = row.get('sampled_false_ready')
    timing = row.get('observation_window')
    return (row.get('verdict') == 'PASS' and isinstance(row.get('chain_key'), str) and row['chain_key'] in targets
            and identifier(row.get('event_id')) and digest(row.get('capture_sha256'))
            and native_fault_scope(row['mode'], row.get('native_fault_scope'))
            and digest(row.get('fault_approval_sha256'))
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
            and archive.get('router_accepted_sockets_verified') is True
            and archive.get('manifest_sha256') == manifest
            and all(archive.get(key) == row[key] for key in ('event_id', 'chain_key', 'native_event_id'))
            and archive.get('topic_id') == row['router_handoff']['kafka_topic_id']
            and all(digest(archive.get(key)) for key in ('approval_sha256', 'checkpoint_manifest_sha256',
                                                         'checkpoint_payload_sha256'))
            and ns_interval(archive.get('recovery_unix_ns'))
            and isolated[0] <= archive['recovery_unix_ns'][0] < archive['recovery_unix_ns'][1] <= isolated[1])


def approved_archive_placement(row):
    archive, handoff = row['isolated_archive_recovery'], row['router_handoff']
    provider = archive.get('archive_provider')
    if 'checkpoint_shard_count' in archive or 'checkpoint_payload_size' in archive:
        count, size = archive.get('checkpoint_shard_count'), archive.get('checkpoint_payload_size')
        if not (uint(size, SHARD_BYTES + 1, MAX_OBJECT_BYTES) and uint(count, 2)
                and count == (size + SHARD_BYTES - 1) // SHARD_BYTES):
            return False
        objects = {'manifest'} | {f'shard_{i:04d}' for i in range(count)}
    else:
        objects = {'manifest', 'payload'}
    return (archive.get('archive_independent_fault_domain_verified') is True
            and fields(provider, {'scope', 'region', 'storage_classes', 'cloudtrail_sha256',
                                  'object_head_sha256', 'request_ids'})
            and provider['scope'] == PROVIDER_SCOPE and matches(REGION, provider['region'])
            and digest(provider['cloudtrail_sha256'])
            and fields(provider['storage_classes'], objects)
            and all(isinstance(storage, str) and storage in STORAGE_CLASSES
                    for storage in provider['storage_classes'].values())
            and fields(provider['object_head_sha256'], objects)
            and all(digest(pin) for pin in provider['object_head_sha256'].values())
            and len({provider['cloudtrail_sha256'], *provider['object_head_sha256'].values()}) == len(objects) + 1
            and fields(provider['request_ids'], objects)
            and all(matches(REQUEST_ID, request) for request in provider['request_ids'].values())
            and len(set(provider['request_ids'].values())) == len(objects)
            and archive.get('parser_capture_sha256') == row['capture_sha256']
            and archive.get('evidence_interval_sha256') == handoff['evidence_interval_sha256'])


def approved_terminal_fault(row, manifest):
    fault, handoff = row.get('terminal_fault'), row['router_handoff']
    scope, verified = TERMINAL_FAULT_MODES[row['mode']]
    return (isinstance(fault, dict) and fault.get('scope') == scope and fault.get(verified) is True
            and uint(fault.get('version'), 1, 1) and fault.get('verdict') == 'PASS'
            and fault.get('manifest_sha256') == manifest
            and fault.get('approval_sha256') == row['fault_approval_sha256']
            and all(fault.get(key) == row[key] for key in ('capture_sha256', 'chain_key', 'event_id'))
            and fault.get('topic_id') == handoff['kafka_topic_id']
            and fault.get('evidence_interval_sha256') == handoff['evidence_interval_sha256'])


def approved_replica_placement(row, manifest):
    placement = row.get('replica_placement')
    handoff = row['router_handoff']
    if (not isinstance(placement, dict) or placement.get('scope') != REPLICA_PLACEMENT_SCOPE
            or placement.get('verdict') != 'PASS' or not uint(placement.get('version'), 1, 1)
            or placement.get('router_accepted_sockets_verified') is not True
            or placement.get('manifest_sha256') != manifest
            or placement.get('parser_capture_sha256') != row['capture_sha256']
            or any(placement.get(key) != row[key] for key in ('chain_key', 'event_id'))
            or any(placement.get(key) != handoff[key]
                   for key in ('kafka_topic_id', 'kafka_topic_sha256', 'evidence_interval_sha256'))
            or not all(digest(placement.get(key)) for key in ('approval_sha256', 'parser_placement_approval_sha256'))
            or not fields(placement.get('inventory_sha256'), {'before', 'after', 'infrastructure'})
            or not all(digest(pin) for pin in placement['inventory_sha256'].values())
            or not fields(placement.get('router_approvals'), {'first', 'second'})):
        return False
    routers = placement['router_approvals']
    return (routers['first'] == handoff['approval_sha256'] and digest(routers['second'])
            and routers['first'] != routers['second'])


def approved_zone_outage(row, manifest):
    outage = row.get('observed_zone_outage')
    handoff = row['router_handoff']
    if (row['native_fault_scope'] != OUTAGE_SCOPE or not isinstance(outage, dict) or outage.get('scope') != OUTAGE_SCOPE
            or not uint(outage.get('version'), 1, 1) or outage.get('zone_fault_execution_verified') is not True
            or outage.get('manifest_sha256') != manifest or outage.get('approval_sha256') != row['fault_approval_sha256']
            or any(outage.get(key) != row[key] for key in ('chain_key', 'capture_sha256', 'event_id', 'native_event_id'))
            or outage.get('evidence_interval_sha256') != handoff['evidence_interval_sha256']
            or not uint(outage.get('old_unavailable_requests'), 1) or not approved_replica_placement(row, manifest)):
        return False
    pins, zones = outage.get('provider_receipt_sha256'), outage.get('zone_ids')
    times, clock = outage.get('observation_unix_ns'), outage.get('observer_clock_uncertainty_ns')
    if (not fields(pins, {'health', 'affected'}) or not all(digest(pin) for pin in pins.values())
            or pins['health'] == pins['affected'] or not fields(zones, {'old', 'new'})
            or not all(matches(r'[a-z0-9]+-az[0-9]+', zone) for zone in zones.values()) or zones['old'] == zones['new']
            or not isinstance(times, dict) or not all(ns_interval(times.get(key)) for key in ('isolated', 'held'))
            or not uint(clock, 0, 60_000 * NS_PER_MS)):
        return False
    window = row['isolated_workload_capacity']['workload']['isolation_interval_unix_ns']
    domains = row['replica_placement'].get('router_domains')
    primary = domains.get('first') if isinstance(domains, dict) else None
    return (window == [times['isolated'][1] + clock, times['held'][0] - clock]
            and matches(REGION, outage.get('region'))
            and isinstance(primary, dict) and primary.get('region') == outage['region']
            and matches(r'[a-z0-9]+-az[0-9]+', primary.get('zone_id')) and primary['zone_id'] != zones['old'])


def approved_dependency_recovery(row, manifest, name):
    evidence = row.get(name)
    handoff = row['router_handoff']
    if (not isinstance(evidence, dict) or evidence.get('scope') != DEPENDENCY_RECOVERY_SCOPES[name]
            or evidence.get('verdict') != 'PASS' or not uint(evidence.get('version'), 1, 1)
            or evidence.get('manifest_sha256') != manifest or not digest(evidence.get('approval_sha256'))
            or any(evidence.get(key) != row[key] for key in ('capture_sha256', 'chain_key', 'event_id'))
            or evidence.get('topic_id') != handoff['kafka_topic_id']
            or evidence.get('evidence_interval_sha256') != handoff['evidence_interval_sha256']):
        return False
    if name == 'kafka_recovery':
        return (row['mode'] == 'zone_fault' and digest(row.get('native_event_id'))
                and evidence.get('native_event_id') == row['native_event_id'])
    return all(isinstance(evidence.get(key), dict) and evidence[key].get('verdict') == 'PASS'
               for key in ('promotion', 'backup_restore'))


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
    archive_placement = {}
    observed_zone_outages = []
    terminal_faults = {name: {} for name in TERMINAL_FAULT_MODES}
    replica_placement = {}
    dependency_recovery = {name: {} for name in DEPENDENCY_RECOVERY_SCOPES}
    missing_parser_socket_binding = []
    missing_router_socket_binding = []
    missing_raw_journal_units = []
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
        parser_bound = row.get('parser_accepted_sockets_verified') is True
        router_bound = row.get('router_accepted_sockets_verified') is True
        raw_units_bound = (row.get('raw_journal_units_verified') is True
                           and digest(row.get('raw_journal_unit_verifier_sha256')))
        if not parser_bound:
            missing_parser_socket_binding.append(case)
        if not router_bound:
            missing_router_socket_binding.append(case)
        if not raw_units_bound:
            missing_raw_journal_units.append(case)
        if not (parser_bound and router_bound and raw_units_bound):
            continue
        owner = targets[row['chain_key']]['owner']
        if mode in TERMINAL_FAULT_MODES:
            if not versioned or not approved_terminal_fault(row, manifest):
                duplicate_or_invalid = True
                continue
            terminal_faults[mode].setdefault(owner, []).append(case)
        if mode == 'zone_fault':
            native_event = row.get('native_event_id')
            if not digest(native_event):
                duplicate_or_invalid = True
                continue
            zone_event = (native_event, row['chain_key']) if row['native_fault_scope'] == OUTAGE_SCOPE else native_event
            if zone_event in seen_native_zones:
                duplicate_or_invalid = True
                continue
            seen_native_zones.add(zone_event)
        if versioned:
            for name, chains in dependency_recovery.items():
                if approved_dependency_recovery(row, manifest, name):
                    chains.setdefault(row['chain_key'], []).append(case)
        if mode == 'zone_fault':
            if not exact_zone_workload(row, manifest):
                continue
            if versioned and approved_zone_outage(row, manifest):
                observed_zone_outages.append(case)
            if approved_archive_recovery(row, manifest):
                archive_recoveries[case] = row['isolated_archive_recovery']
                if approved_archive_placement(row):
                    archive_placement.setdefault(row['chain_key'], []).append(case)
        modes[FAULT_FAMILIES.get(mode, mode)].append(case)
        owners[owner].append(case)
        if versioned:
            router_handoffs[case] = row['router_handoff']
            if approved_replica_placement(row, manifest):
                replica_placement.setdefault(row['chain_key'], []).append(case)
    coverage = (versioned and bool(rows) and report.get('missing_cases') == [] and not duplicate_or_invalid
                and not (missing_parser_socket_binding or missing_router_socket_binding or missing_raw_journal_units)
                and all(modes.values()) and all(owners.values()))
    verdict = scoped_verdict(binding, coverage, observed_false_ready=false_ready or failed_case)
    return dict(verdict=verdict, validated_campaign_v2=bool(versioned),
                fault_modes={mode: sorted(cases) for mode, cases in modes.items()},
                owner_runtimes={owner: sorted(cases) for owner, cases in owners.items()},
                missing_fault_modes=sorted(mode for mode, cases in modes.items() if not cases),
                missing_owner_runtimes=sorted(owner for owner, cases in owners.items() if not cases),
                missing_parser_socket_binding_cases=sorted(missing_parser_socket_binding),
                missing_router_socket_binding_cases=sorted(missing_router_socket_binding),
                missing_raw_journal_unit_cases=sorted(missing_raw_journal_units),
                router_handoffs=router_handoffs, archive_recoveries=archive_recoveries,
                archive_placement={chain: sorted(cases) for chain, cases in archive_placement.items()},
                missing_archive_placement_chains=sorted(targets.keys() - archive_placement.keys()),
                observed_zone_outages=sorted(observed_zone_outages),
                terminal_faults={
                    name: dict(owner_runtimes={owner: sorted(cases) for owner, cases in covered.items()},
                               missing_owner_runtimes=sorted(owners.keys() - covered.keys()))
                    for name, covered in terminal_faults.items()
                },
                replica_placement={chain: sorted(cases) for chain, cases in replica_placement.items()},
                missing_replica_placement_chains=sorted(targets.keys() - replica_placement.keys()),
                dependency_recovery={
                    name: dict(cases={chain: sorted(cases) for chain, cases in chains.items()},
                               missing_chains=sorted(targets.keys() - chains.keys()))
                    for name, chains in dependency_recovery.items()
                })


def source_approval_issue(slo_row, source_row):
    approval = slo_row.get('source_approval') if isinstance(slo_row, dict) else None
    if not (fields(approval, SOURCE_APPROVAL_FIELDS) and digest(slo_row.get('policy_sha256'))
            and matches(SOURCE_OPERATOR, approval['witness_operator'])
            and digest(approval['witness_url_sha256']) and approval['witness_url_sha256'] != '0' * 64
            and isinstance(approval['owner_operators'], list) and approval['owner_operators']
            and all(matches(SOURCE_OPERATOR, operator) for operator in approval['owner_operators'])):
        return 'STAGE1_SLO_SOURCE_APPROVAL_MISSING_OR_INVALID'
    if not (isinstance(source_row, dict) and source_row.get('verdict') == 'PASS'
            and digest(source_row.get('transition_approval_sha256')) and digest(source_row.get('topology_sha256'))):
        return 'STAGE1_NATIVE_SOURCE_TOPOLOGY_UNVERIFIED'
    endpoints = source_row.get('source_endpoints')
    if not (isinstance(endpoints, list) and len(endpoints) == 2
            and all(fields(endpoint, {'operator', 'endpoint_sha256'})
                    and matches(SOURCE_OPERATOR, endpoint['operator']) and digest(endpoint['endpoint_sha256'])
                    and endpoint['endpoint_sha256'] != '0' * 64 for endpoint in endpoints)):
        return 'STAGE1_NATIVE_SOURCE_TOPOLOGY_UNVERIFIED'
    operators = {endpoint['operator'] for endpoint in endpoints}
    urls = {endpoint['endpoint_sha256'] for endpoint in endpoints}
    if len(operators) != 2 or len(urls) != 2:
        return 'STAGE1_NATIVE_SOURCE_TOPOLOGY_UNVERIFIED'
    if approval['witness_operator'] in operators:
        return 'STAGE1_SLO_WITNESS_OPERATOR_MATCHES_OWNER_SOURCE'
    if approval['witness_url_sha256'] in urls:
        return 'STAGE1_SLO_WITNESS_URL_MATCHES_OWNER_SOURCE'
    if not operators.issubset(approval['owner_operators']):
        return 'STAGE1_SLO_OWNER_SOURCE_APPROVAL_INCOMPLETE'
    if approval['witness_operator'] in approval['owner_operators']:
        return 'STAGE1_SLO_SOURCE_APPROVAL_MISSING_OR_INVALID'
    return None


def verify_steady_state_source_binding(slo_report, slo_binding, source_report, source_binding, targets):
    slo_rows = slo_report.get('chains') if slo_binding not in ('NOT_EVALUATED', 'INVALID_ARTIFACT') else None
    source_rows = source_report.get('chains') if source_binding in ('PASS', 'INCONCLUSIVE') else None
    if source_binding == 'PASS' and not (fields(source_rows, targets.keys()) and source_report.get('missing_chains') == []):
        source_rows = None
    slo_rows = slo_rows if isinstance(slo_rows, dict) else {}
    source_rows = source_rows if isinstance(source_rows, dict) else {}
    qualified, reasons = [], {}
    for chain in sorted(targets):
        issue = source_approval_issue(slo_rows.get(chain), source_rows.get(chain))
        if issue is None:
            qualified.append(chain)
        else:
            reasons[chain] = issue
    return dict(verdict='PASS' if source_binding == 'PASS' and not reasons else 'INCONCLUSIVE',
                qualified_chains=qualified, missing_chains=list(reasons), reasons=reasons)


def verify_stage1_field(slo_report, operational_report, *, expected_manifest_sha256, expected_targets_sha256,
                        source_report=None):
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
    unproven = list(DESIGN_SCOPE_INPUTS)
    source_binding = binding_status(source_report, SOURCE_SCOPE, manifest, targets_sha256)
    sources = verify_steady_state_source_binding(slo_report, slo_binding, source_report, source_binding, targets)
    if sources['verdict'] == 'PASS':
        unproven.remove(SOURCE_DESIGN_SCOPE)
    if operational['archive_recoveries']:
        unproven.remove(ARCHIVE_ISOLATION_SCOPE)
    if not operational['missing_archive_placement_chains']:
        unproven.remove(ARCHIVE_PLACEMENT_SCOPE)
    if operational['observed_zone_outages']:
        unproven.remove(ZONE_OUTAGE_SCOPE)
    if all(not terminal['missing_owner_runtimes'] for terminal in operational['terminal_faults'].values()):
        unproven.remove(TERMINAL_FAILURE_SCOPE)
    replica_placement_complete = not operational['missing_replica_placement_chains']
    if replica_placement_complete:
        unproven.remove(REPLICA_DESIGN_SCOPE)
    for name, recovery in operational['dependency_recovery'].items():
        recovery['verdict'] = 'INCONCLUSIVE' if recovery['missing_chains'] else 'PASS'
        if recovery['verdict'] == 'PASS':
            unproven.remove(DEPENDENCY_DESIGN_SCOPES[name])
    return dict(version=1, scope=SCOPE, verdict=verdict, machine_checks_met=all(checks.values()),
                manifest_sha256=manifest, targets_sha256=targets_sha256, checks=checks,
                missing_checks=[name for name, checked in checks.items() if not checked],
                steady_state_slo=steady, operational_takeover_slo=operational, steady_state_source_binding=sources,
                missing_fault_modes=operational['missing_fault_modes'],
                missing_owner_runtimes=operational['missing_owner_runtimes'],
                missing_parser_socket_binding_cases=operational['missing_parser_socket_binding_cases'],
                missing_router_socket_binding_cases=operational['missing_router_socket_binding_cases'],
                missing_raw_journal_unit_cases=operational['missing_raw_journal_unit_cases'],
                qualifying_zone_cases=operational['fault_modes']['zone_fault'],
                observed_zone_outages=operational['observed_zone_outages'],
                router_handoffs=operational['router_handoffs'],
                replica_placement=operational['replica_placement'],
                replica_placement_verdict='PASS' if replica_placement_complete else 'INCONCLUSIVE',
                missing_replica_placement_chains=operational['missing_replica_placement_chains'],
                dependency_recovery=operational['dependency_recovery'],
                archive_placement=operational['archive_placement'],
                missing_archive_placement_chains=operational['missing_archive_placement_chains'],
                terminal_faults=operational['terminal_faults'],
                archive_recoveries=operational['archive_recoveries'], unproven_design_scopes=unproven,
                missing_design_scope_inputs={scope: DESIGN_SCOPE_INPUTS[scope] for scope in unproven})
