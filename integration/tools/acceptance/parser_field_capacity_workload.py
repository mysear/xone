"""Measure verified survivor commits and Router application during AWS zone isolation."""

from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_fault import NS_PER_MS
from parser_field_journal import ANCHOR_FIELDS, MAX_UNITS
from parser_field_router import snapshot_key
from parser_field_writer import SCOPE as CHECKPOINT_SCOPE
from parser_field_zone import SCOPE as ZONE_SCOPE


SCOPE = 'FIELD_AZ_SURVIVOR_CANONICAL_COMMIT_WORKLOAD'
LABEL = 'FIELD_CAPACITY_WORKLOAD'
MS_PER_MINUTE = 60_000
MAX_WINDOW_MS = 3_600_000
WORKLOAD_POLICY_FIELDS = {'min_isolated_duration_ms', 'max_router_sample_gap_ms',
                          'min_canonical_commits', 'min_canonical_commits_per_minute'}


def validate_workload_policy(policy):
    require(fields(policy, WORKLOAD_POLICY_FIELDS)
            and uint(policy['min_isolated_duration_ms'], 1, MAX_WINDOW_MS)
            and uint(policy['max_router_sample_gap_ms'], 1, MAX_WINDOW_MS)
            and uint(policy['min_canonical_commits'], 1, MAX_UNITS)
            and uint(policy['min_canonical_commits_per_minute'], 1), LABEL + '_POLICY')
    return policy


def isolation_window(fault):
    require(fault.get('scope') == ZONE_SCOPE and fault.get('zone_fault_execution_verified') is True,
            LABEL + '_ZONE_FAULT')
    uncertainty = fault['observer_clock_uncertainty_ns']
    require(uint(uncertainty, 0, MS_PER_MINUTE * NS_PER_MS), LABEL + '_ZONE_CLOCK')
    isolated, held = (fault['observation_unix_ns'][phase] for phase in ('isolated', 'held'))
    require(all(isinstance(row, list) and len(row) == 2 and uint(row[0], 1) and uint(row[1], row[0])
                for row in (isolated, held)), LABEL + '_ZONE_CLOCK')
    start, end = isolated[1] + uncertainty, held[0] - uncertainty
    require(start < end, LABEL + '_ZONE_CLOCK')
    return start, end


def journal_positions(journal_units):
    require(isinstance(journal_units, (list, tuple)) and 2 <= len(journal_units) <= MAX_UNITS, LABEL + '_JOURNAL')
    positions = {row['next_offset']: index for index, row in enumerate(journal_units)}
    require(len(positions) == len(journal_units), LABEL + '_JOURNAL')
    return positions


def read_tip(tip, journal_units, positions, writer_epoch, topic_id, zone):
    started, ended = tip['started'], tip['ended']
    require(uint(tip['version'], 2, 2) and tip['scope'] == CHECKPOINT_SCOPE and tip['topic_id'] == topic_id
            and uint(tip['partition'], 0, 0) and digest(tip['holder_sha256']) and digest(tip['topic_sha256'])
            and uint(tip['begin_offset']) and uint(tip['next_offset'], tip['begin_offset'] + 1)
            and tip['reference']['writer_epoch'] == writer_epoch and uint(started, zone[0], zone[1])
            and uint(ended, started, zone[1]), LABEL + '_TAIL_TIP')
    index = positions.get(tip['next_offset'])
    require(index is not None and all(tip[key] == journal_units[index][key] for key in ANCHOR_FIELDS if key != 'reference')
            and snapshot_key(tip['reference']) == snapshot_key(journal_units[index]['reference']), LABEL + '_TAIL_TIP_JOURNAL')
    return index


def matched_router_tip(samples, tip, zone, max_gap_ns, *, closing=False):
    expected_key = snapshot_key(tip['reference'])
    ordered = reversed(samples) if closing else iter(samples)
    for row in ordered:
        if (row['ready'] is True and row['offset'] == tip['next_offset'] and row['key'] == expected_key
                and row['topic_id'] == tip['topic_id'] and zone[0] <= row['started'] <= row['ended'] <= zone[1]
                and max(row['ended'], tip['ended']) - min(row['started'], tip['started']) <= max_gap_ns):
            return row
    raise ValueError(LABEL + ('_ROUTER_CLOSING_TIP' if closing else '_ROUTER_OPENING_TIP'))


def verify_router_window(samples, journal_units, positions, outer, writer_epoch, topic_id, max_gap_ns):
    previous = None
    count = 0
    for row in samples:
        if row['ended'] < outer[0] or row['started'] > outer[1]:
            continue
        require(row['ready'] is True and row['reference']['writer_epoch'] == writer_epoch
                and row['topic_id'] == topic_id, LABEL + '_ROUTER_NOT_READY')
        index = positions.get(row['offset'])
        require(index is not None and row['key'] == snapshot_key(row['reference'])
                and row['key'] == snapshot_key(journal_units[index]['reference']), LABEL + '_ROUTER_JOURNAL')
        if previous is not None:
            previous_start, previous_index = previous
            require(index >= previous_index, LABEL + '_ROUTER_REGRESSION')
            require(row['ended'] - previous_start <= max_gap_ns, LABEL + '_ROUTER_SAMPLE_GAP')
        previous = row['started'], index
        count += 1
    return count


def canonical_work(journal_units, writer_epoch):
    first = journal_units[0]['reference']
    chain = first['block']['chain_key']
    solana = chain.startswith('solana:')
    previous, commits = journal_units[0], 0
    for row in journal_units[1:]:
        old, new = previous['reference'], row['reference']
        old_block, new_block = old['block'], new['block']
        require(previous['next_offset'] <= row['begin_offset'] and new['journal_seq'] == old['journal_seq'] + 1
                and new['writer_epoch'] == writer_epoch and new['canonical_epoch'] == first['canonical_epoch']
                and new_block['chain_key'] == chain, LABEL + '_JOURNAL_CONTINUITY')
        kind = row['unit_kind']
        distance = new_block['number_or_slot'] - old_block['number_or_slot']
        generation = new['online_generation'] - old['online_generation']
        if kind == 'ONLINE_BASELINE_COMMIT' and new_block == old_block:
            require(generation > 0, LABEL + '_CANONICAL_TRANSITION')
        else:
            require(distance > 0 and ((kind == 'BLOCK_COMMIT' and generation == 0)
                                     or (solana and kind == 'ONLINE_BASELINE_COMMIT' and generation == 1)),
                    LABEL + '_CANONICAL_TRANSITION')
            if solana or distance == 1:
                require(new_block['parent_hash'] == old_block['hash'], LABEL + '_CANONICAL_PARENT')
            else:
                # Native Kafka interval v2 verifies the linked first block of a multi-block Avalanche settlement.
                require(chain == 'evm:43114', LABEL + '_CANONICAL_PARENT')
            commits += 1
        previous = row
    return commits


def verify_capacity_workload(fault, router_samples, journal_units, policy, *, writer_epoch, topic_id, tips):
    """Replay validated native tail tips, archive Units, and mTLS Router observations."""
    validate_workload_policy(policy)
    zone = isolation_window(fault)
    require(uint(writer_epoch, 1) and matches(r'[0-9a-f]{32}', topic_id) and topic_id != '0' * 32
            and fields(tips, {'opening', 'closing'}), LABEL + '_WRITER')
    opening, closing = tips['opening'], tips['closing']
    require(all(opening[key] == closing[key] for key in ('holder_sha256', 'topic_sha256')), LABEL + '_WRITER')
    positions = journal_positions(journal_units)
    first, last = (read_tip(tip, journal_units, positions, writer_epoch, topic_id, zone) for tip in (opening, closing))
    require(first < last, LABEL + '_TAIL_TIP_PROGRESS')
    require(isinstance(router_samples, (list, tuple)) and len(router_samples) >= 2
            and all(uint(row['started'], 1) and uint(row['ended'], row['started']) for row in router_samples)
            and all(a['started'] <= b['started'] for a, b in zip(router_samples, router_samples[1:])),
            LABEL + '_ROUTER_CLOCK')
    max_gap_ns = policy['max_router_sample_gap_ms'] * NS_PER_MS
    first_sample = matched_router_tip(router_samples, opening, zone, max_gap_ns)
    last_sample = matched_router_tip(router_samples, closing, zone, max_gap_ns, closing=True)
    lower, upper = max(opening['ended'], first_sample['ended']), min(closing['started'], last_sample['started'])
    require(upper - lower >= policy['min_isolated_duration_ms'] * NS_PER_MS, LABEL + '_DURATION')
    outer = [min(opening['started'], first_sample['started']), max(closing['ended'], last_sample['ended'])]
    matched = verify_router_window(router_samples, journal_units, positions, outer, writer_epoch, topic_id, max_gap_ns)
    commits = canonical_work(journal_units[first:last + 1], writer_epoch)
    rate_numerator = commits * MS_PER_MINUTE * NS_PER_MS
    span = outer[1] - outer[0]
    checks = dict(canonical_count=commits >= policy['min_canonical_commits'],
                  canonical_rate=rate_numerator >= policy['min_canonical_commits_per_minute'] * span)
    return dict(version=1, scope=SCOPE, capacity_workload_verified=True, verdict='PASS' if all(checks.values()) else 'FAIL',
                checks=checks, isolation_interval_unix_ns=list(zone),
                workload_interval_unix_ns=[lower, upper], workload_outer_interval_unix_ns=outer,
                matched_router_samples=matched, canonical_commits=commits,
                canonical_commits_per_minute_lower_bound=rate_numerator // span,
                first_journal_seq=opening['reference']['journal_seq'], last_journal_seq=closing['reference']['journal_seq'],
                router_topic_id=topic_id, writer_epoch=writer_epoch)
