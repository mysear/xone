"""Reverify observed Kafka and PostgreSQL margins during one verified AZ exercise."""

from pathlib import Path

from parser_field_capacity import SCOPE as CAPACITY_SCOPE
from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json


SCOPE = 'FIELD_PARSER_ISOLATED_DEPENDENCIES'
CAPTURE_SCOPE = 'PARSER_DEPENDENCY_OBSERVATIONS'
PROBES = {'kafka': 'EVIDENCE_DEPENDENCY_KAFKA', 'postgres': 'EVIDENCE_DEPENDENCY_POSTGRES'}
IDENTITY_FIELDS = {'manifest_sha256', 'capture_sha256', 'capacity_approval_sha256', 'writer_journal_approval_sha256',
                   'event_id', 'nonce', 'native_event_id', 'chain_key'}
LIMIT_FIELDS = {'observer_clock_uncertainty_ms', 'min_samples', 'max_sample_gap_ms', 'max_probe_elapsed_ms',
                'max_pair_skew_ms', 'kafka_expected_min_isr', 'min_kafka_isr_headroom',
                'min_postgres_connection_headroom', 'min_postgres_sync_standbys',
                'max_postgres_sync_flush_lag_bytes'}
APPROVAL_FIELDS = {'version', 'scope', 'capture', 'kafka_cluster_id', 'postgres_cluster_id'} | IDENTITY_FIELDS | LIMIT_FIELDS
CAPTURE_FIELDS = {'version', 'scope', 'chain_key', 'event_id', 'nonce', 'samples'}
OBSERVATION_FIELDS = {'offset_ns', 'started_unix_ns', 'finished_unix_ns', 'elapsed_ns', 'state', 'error'}
KAFKA_FIELDS = {'cluster_id', 'topic_id', 'partition', 'leader_id', 'leader_epoch', 'replicas', 'isr',
                'offline_replicas', 'min_isr'}
FENCE_FIELDS = {'owner_service', 'owner_assignment_version', 'writer_epoch', 'canonical_epoch', 'online_generation'}
POSTGRES_FIELDS = {'chain_key', 'cluster_id', 'holder_sha256', 'topic_id', 'topic_sha256', 'journal_seq', 'lease_remaining_ms',
                   'client_connections', 'usable_client_connections', 'synchronous_standbys', 'max_flush_lag_bytes'} | FENCE_FIELDS
MAX_SAMPLES = 1_200
MAX_BROKERS = (1 << 15) - 1
MAX_WINDOW_MS = 3_600_000
MAX_CAPTURE_BYTES = 4 << 20
MAX_BROKER_ID = (1 << 31) - 1


def read_approval(path, sha256, release, capacity, zone, journal, writer):
    approval = pinned_json(path, sha256, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL_FIELDS) and uint(approval['version'], 1, 1)
            and approval['scope'] == SCOPE, 'FIELD_DEPENDENCIES_APPROVAL')
    expected = dict(manifest_sha256=release['manifest_sha256'], capture_sha256=release['capture_sha256'],
                    capacity_approval_sha256=capacity['approval_sha256'], writer_journal_approval_sha256=journal['approval_sha256'],
                    event_id=capacity['event_id'], nonce=capacity['nonce'], native_event_id=zone['native_event_id'],
                    chain_key=capacity['chain_key'])
    require(all(approval[key] == value for key, value in expected.items())
            and approval['chain_key'] == writer['reference']['block']['chain_key']
            and matches(r'[0-9a-f]{32}', approval['nonce']), 'FIELD_DEPENDENCIES_RELEASE_BINDING')
    require(matches(r'[!-~]{1,128}', approval['kafka_cluster_id']) and digest(approval['postgres_cluster_id'])
            and uint(approval['observer_clock_uncertainty_ms'], 0, 60_000)
            and uint(approval['min_samples'], 2, MAX_SAMPLES)
            and uint(approval['kafka_expected_min_isr'], 1, MAX_BROKER_ID)
            and uint(approval['min_kafka_isr_headroom'], 0, MAX_BROKERS)
            and uint(approval['min_postgres_connection_headroom'], 1)
            and uint(approval['min_postgres_sync_standbys'], 1)
            and uint(approval['max_postgres_sync_flush_lag_bytes'])
            and all(uint(approval[name], 1, MAX_WINDOW_MS) for name in
                    ('max_probe_elapsed_ms', 'max_pair_skew_ms', 'max_sample_gap_ms')), 'FIELD_DEPENDENCIES_LIMITS')
    return approval


def broker_ids(value):
    require(isinstance(value, list) and len(value) <= MAX_BROKERS
            and all(uint(item, 0, MAX_BROKER_ID) for item in value) and value == sorted(set(value)),
            'FIELD_DEPENDENCIES_KAFKA_REPLICAS')
    return set(value)


def kafka_metrics(state, policy, writer):
    require(fields(state, KAFKA_FIELDS) and state['cluster_id'] == policy['kafka_cluster_id']
            and state['topic_id'] == writer['topic_id'] and uint(state['partition'], 0, 0),
            'FIELD_DEPENDENCIES_KAFKA_IDENTITY')
    replicas, isr, offline = (broker_ids(state[key]) for key in ('replicas', 'isr', 'offline_replicas'))
    leader = state['leader_id']
    require(uint(leader, 0, MAX_BROKER_ID) and uint(state['leader_epoch'], 0, MAX_BROKER_ID)
            and leader in isr and isr <= replicas and offline <= replicas and not isr & offline
            and uint(state['min_isr'], 1, MAX_BROKER_ID), 'FIELD_DEPENDENCIES_KAFKA_STATE')
    headroom = len(isr) - state['min_isr']
    return dict(isr_headroom=headroom, isr_headroom_met=headroom >= policy['min_kafka_isr_headroom'],
                approved_min_isr_met=state['min_isr'] == policy['kafka_expected_min_isr'])


def postgres_metrics(state, policy, writer, journal_by_seq):
    require(fields(state, POSTGRES_FIELDS) and state['chain_key'] == policy['chain_key']
            and state['cluster_id'] == policy['postgres_cluster_id']
            and all(state[name] == writer[name] for name in ('holder_sha256', 'topic_id', 'topic_sha256')),
            'FIELD_DEPENDENCIES_POSTGRES_IDENTITY')
    require(isinstance(state['owner_service'], str) and bool(state['owner_service'])
            and all(uint(state[name], 1) for name in FENCE_FIELDS - {'owner_service'})
            and uint(state['journal_seq'], 1) and uint(state['lease_remaining_ms'], 1, MAX_WINDOW_MS)
            and uint(state['client_connections'], 1) and uint(state['usable_client_connections'], 1)
            and uint(state['synchronous_standbys']) and uint(state['max_flush_lag_bytes']),
            'FIELD_DEPENDENCIES_POSTGRES_STATE')
    ref = journal_by_seq.get(state['journal_seq'])
    require(ref is not None and all(state[name] == ref[name] for name in FENCE_FIELDS)
            and all(state[name] == writer['reference'][name]
                    for name in ('owner_service', 'owner_assignment_version', 'writer_epoch', 'canonical_epoch')),
            'FIELD_DEPENDENCIES_POSTGRES_FENCE')
    headroom = state['usable_client_connections'] - state['client_connections']
    return dict(connection_headroom=headroom, synchronous_standbys=state['synchronous_standbys'],
                max_sync_flush_lag_bytes=state['max_flush_lag_bytes'],
                connection_headroom_met=headroom >= policy['min_postgres_connection_headroom'],
                synchronous_standbys_met=state['synchronous_standbys'] >= policy['min_postgres_sync_standbys'],
                sync_flush_lag_met=state['max_flush_lag_bytes'] <= policy['max_postgres_sync_flush_lag_bytes'])


def observation_bounds(raw, error_code, clock):
    require(fields(raw, OBSERVATION_FIELDS) and uint(raw['offset_ns']) and uint(raw['elapsed_ns'], 1)
            and uint(raw['started_unix_ns'], 1) and uint(raw['finished_unix_ns'], raw['started_unix_ns'])
            and ((raw['error'] is None and isinstance(raw['state'], dict))
                 or (raw['error'] == error_code and raw['state'] is None)), 'FIELD_DEPENDENCIES_OBSERVATION')
    start, finish = raw['started_unix_ns'], raw['finished_unix_ns']
    offset, elapsed = raw['offset_ns'], raw['elapsed_ns']
    return (start - clock, finish + clock), (start - offset, finish - offset - elapsed)


def check_order(name, current, previous):
    if previous is None:
        return
    if name == 'kafka':
        require(current['leader_epoch'] >= previous['leader_epoch']
                and (current['leader_epoch'] != previous['leader_epoch'] or current['leader_id'] == previous['leader_id']),
                'FIELD_DEPENDENCIES_KAFKA_LEADER_REGRESSION')
    else:
        require(current['journal_seq'] >= previous['journal_seq'], 'FIELD_DEPENDENCIES_POSTGRES_FENCE_REGRESSION')


def collect_metrics(raw, policy, writer, journal_by_seq, isolation, window, workload):
    require(fields(raw, CAPTURE_FIELDS) and uint(raw['version'], 1, 1) and raw['scope'] == CAPTURE_SCOPE
            and all(raw[key] == policy[key] for key in ('chain_key', 'event_id', 'nonce'))
            and isinstance(raw['samples'], list) and 2 <= len(raw['samples']) <= MAX_SAMPLES,
            'FIELD_DEPENDENCIES_CAPTURE')
    clock = policy['observer_clock_uncertainty_ms'] * NS_PER_MS
    max_gap = policy['max_sample_gap_ms'] * NS_PER_MS
    max_elapsed = policy['max_probe_elapsed_ms'] * NS_PER_MS
    max_skew = policy['max_pair_skew_ms'] * NS_PER_MS
    origin_lower, origin_upper = None, None
    previous_start, previous_end, previous_state = {}, {}, {}
    spans = {name: [] for name in PROBES}
    metrics = {name: [] for name in PROBES}
    projected_sequences = set()
    crosses_gap, exceeds_elapsed, exceeds_skew = False, False, False
    complete_samples = 0
    for sample in raw['samples']:
        require(fields(sample, PROBES.keys()), 'FIELD_DEPENDENCIES_SAMPLE')
        offsets = [sample[name].get('offset_ns') if isinstance(sample[name], dict) else None for name in PROBES]
        require(all(uint(offset) for offset in offsets), 'FIELD_DEPENDENCIES_OBSERVATION')
        exceeds_skew |= max(offsets) - min(offsets) > max_skew
        whole_sample_inside = True
        projected = None
        for name, error in PROBES.items():
            obs = sample[name]
            bounds, origins = observation_bounds(obs, error, clock)
            for origin in origins:
                origin_lower = origin - clock if origin_lower is None else max(origin_lower, origin - clock)
                origin_upper = origin + clock if origin_upper is None else min(origin_upper, origin + clock)
            start, end = bounds
            require(isolation[0] <= start <= end <= isolation[1], 'FIELD_DEPENDENCIES_OUTSIDE_ISOLATION')
            offset = obs['offset_ns']
            require(offset >= previous_end.get(name, 0), 'FIELD_DEPENDENCIES_MONOTONIC_ORDER')
            previous_end[name] = offset + obs['elapsed_ns']
            if spans[name]:
                crosses_gap |= offset - previous_start[name] > max_gap
            previous_start[name] = offset
            spans[name].append(bounds)
            exceeds_elapsed |= obs['elapsed_ns'] > max_elapsed
            state = obs['state']
            whole_sample_inside &= window[0] <= start <= end <= window[1] and state is not None
            if state is None:
                continue
            measurement = (kafka_metrics(state, policy, writer) if name == 'kafka'
                           else postgres_metrics(state, policy, writer, journal_by_seq))
            if name == 'postgres':
                projected = state['journal_seq']
            check_order(name, state, previous_state.get(name))
            previous_state[name] = state
            metrics[name].append(measurement)
        complete_samples += whole_sample_inside
        if whole_sample_inside and workload['first_journal_seq'] <= projected <= workload['last_journal_seq']:
            projected_sequences.add(projected)
    require(origin_lower is not None and 0 < origin_lower <= origin_upper, 'FIELD_DEPENDENCIES_CAPTURE_CLOCK')
    covers_window = all(spans[name][0][1] <= window[0] + max_gap
                        and spans[name][-1][0] >= window[1] - max_gap for name in PROBES)
    checks = dict(probe_success=all(len(rows) == len(raw['samples']) for rows in metrics.values()),
                  sufficient_paired_samples=complete_samples >= policy['min_samples'], covered_window=covers_window,
                  sample_gaps_met=not crosses_gap, probe_elapsed_met=not exceeds_elapsed, paired_skew_met=not exceeds_skew,
                  postgres_projected_journal_progress=len(projected_sequences) >= 2)
    return metrics, checks, complete_samples, len(projected_sequences)


def verify_field_dependencies(approval_path, approval_sha256, parser_release, journal_units):
    """Verify a narrow dependency report from evidence reverified in this process."""
    capacity = parser_release['capacity']
    zone = parser_release['zone_fault']
    journal = parser_release['writer_journal_interval']
    writer = parser_release['writer_checkpoints']['checkpoints']['new']
    workload = capacity['workload']
    require(parser_release['field_release_verified'] is True and capacity['scope'] == CAPACITY_SCOPE
            and capacity['verdict'] in ('PASS', 'FAIL', 'INCONCLUSIVE') and zone['zone_fault_execution_verified'] is True
            and workload['capacity_workload_verified'] is True and workload['router_topic_id'] == writer['topic_id']
            and workload['writer_epoch'] == writer['reference']['writer_epoch']
            and capacity['native_event_id'] == zone['native_event_id']
            and capacity['manifest_sha256'] == parser_release['manifest_sha256']
            and journal['writer_journal_verified'] is True and journal['version'] == 2
            and parser_release['router_consumption']['router_native_topic_identity_verified'] is True,
            'FIELD_DEPENDENCIES_REQUIRES_CAPACITY_AND_NATIVE_CONTINUITY')
    approval_path = Path(approval_path)
    policy = read_approval(approval_path, approval_sha256, parser_release, capacity, zone, journal, writer)
    entry = policy['capture']
    require(fields(entry, {'path', 'sha256'}) and isinstance(entry['path'], str) and bool(entry['path'])
            and digest(entry['sha256']), 'FIELD_DEPENDENCIES_CAPTURE_INPUT')
    raw = pinned_json(approval_path.parent / entry['path'], entry['sha256'], MAX_CAPTURE_BYTES)
    isolation = workload['isolation_interval_unix_ns']
    window = capacity['resource_interval_unix_ns']
    require(isolation[0] <= window[0] < window[1] <= isolation[1], 'FIELD_DEPENDENCIES_RESOURCE_INTERVAL')
    journal_by_seq = {unit['reference']['journal_seq']: unit['reference'] for unit in journal_units}
    require(len(journal_by_seq) == len(journal_units)
            and journal_by_seq.get(writer['reference']['journal_seq']) == writer['reference'], 'FIELD_DEPENDENCIES_JOURNAL')
    metrics, cadence, samples, projections = collect_metrics(raw, policy, writer, journal_by_seq, isolation, window, workload)
    health = {key: all(row[key] for row in rows) if rows else None
              for name, rows in metrics.items()
              for key in (('isr_headroom_met', 'approved_min_isr_met') if name == 'kafka'
                          else ('connection_headroom_met', 'synchronous_standbys_met', 'sync_flush_lag_met'))}
    verdict = ('FAIL' if False in health.values() else
               'PASS' if all(health.values()) and all(cadence.values()) else 'INCONCLUSIVE')
    return dict(version=1, scope=SCOPE, verdict=verdict, approval_sha256=approval_sha256,
                dependency_capture_sha256=entry['sha256'], event_id=policy['event_id'], chain_key=policy['chain_key'],
                manifest_sha256=policy['manifest_sha256'], native_event_id=policy['native_event_id'],
                resource_interval_unix_ns=window, complete_samples=samples, projected_journal_positions=projections,
                checks=cadence | health,
                minimum_observed_isr_headroom=min((row['isr_headroom'] for row in metrics['kafka']), default=None),
                minimum_observed_connection_headroom=min((row['connection_headroom'] for row in metrics['postgres']), default=None),
                minimum_observed_synchronous_standbys=min((row['synchronous_standbys'] for row in metrics['postgres']), default=None),
                maximum_observed_sync_flush_lag_bytes=max((row['max_sync_flush_lag_bytes'] for row in metrics['postgres']), default=None))
