#!/usr/bin/env python3
"""Check Pebble counters and optional local event intervals against the eight-chain replay."""
import argparse
from http.client import HTTPConnection
import json
from pathlib import Path
import re
import time
from urllib.parse import urlsplit

from grid_parity import read, require
from shared_evm_replay import CHAINS
from shared_update_latency import ACTIVE, SOLANA, audit


COUNTERS = ('wal_written_bytes_total', 'flushes_total', 'compactions_total', 'compaction_ns_total')
FIELDS = {*COUNTERS, 'wal_disk_bytes', 'disk_bytes', 'flushes_in_progress',
          'compactions_in_progress', 'compaction_debt_bytes'}
PHASES = ('initial', 'stable_1', 'stable_2', 'restored')


def parse_metrics(lines):
    values = {chain: {} for chain in CHAINS}
    for line in lines:
        match = re.fullmatch(r'xone_pebble_([a-z_]+)\{chain="(evm:[0-9]+)"\} ([0-9]+)(?:\.([0-9]{9}))?', line)
        require(match is not None, 'PEBBLE_METRIC_FORMAT')
        name, chain, integer, fraction = match.groups()
        require((name == 'compaction_seconds_total') == bool(fraction), 'PEBBLE_METRIC_UNIT')
        if fraction:
            name = 'compaction_ns_total'
        require(chain in values and name in FIELDS and name not in values[chain], 'PEBBLE_METRIC_FIELD')
        values[chain][name] = int(integer + (fraction or ''))
    for row in values.values():
        require(row.keys() == FIELDS and row['disk_bytes'] >= row['wal_disk_bytes']
                and row['wal_written_bytes_total'] > 0, 'PEBBLE_METRIC_SCOPE')
    return values


def collect_metrics(parser, phase, engine):
    # Only talk to the local process, without proxies or redirects.
    url = urlsplit(parser)
    require(url.scheme == 'http' and url.hostname == '127.0.0.1' and url.port, engine.upper() + '_LOCAL')
    conn = HTTPConnection(url.hostname, url.port, timeout=5)
    start = time.monotonic_ns()
    wall = time.time_ns()
    end = time.monotonic_ns()
    try:
        conn.request('GET', '/metrics')
        response = conn.getresponse()
        raw = response.read(2**20 + 1)
        require(response.status == 200 and len(raw) <= 2**20, engine.upper() + '_HTTP')
    finally:
        conn.close()
    finished = time.monotonic_ns()
    lines = [line for line in raw.decode().splitlines() if line.startswith(f'xone_{engine}_')]
    return dict(phase=phase, start_ns=start, wall_ns=wall, clock_end_ns=end, finished_ns=finished, lines=lines)


def collect(parser, phase):
    sample = collect_metrics(parser, phase, 'pebble')
    parse_metrics(sample['lines'])
    return sample


def sample_offsets(samples, timing, engine):
    require([s['phase'] for s in samples] == list(PHASES), engine.upper() + '_SAMPLE_COUNT')
    waves = [w for w in timing['waves'] if w['stage'] == 'stable' or w['router'] in ('original', 'rebuilt')]
    steps = timing['actual_overlap']['steps']
    # During a crash replay the original Router survives the first advance.
    # The initial snapshots must still precede both events.
    until = [min(timing['recovery']['original_stopped_ns'], steps[0]['advance_ns']), steps[1]['advance_ns'],
             timing['recovery']['rebuild_start_ns'], 1 << 63]
    offsets = []
    for sample, wave, latest in zip(samples, waves, until, strict=True):
        start, wall, end, finished = (sample[k] for k in ('start_ns', 'wall_ns', 'clock_end_ns', 'finished_ns'))
        require(all(type(i) is int and i > 0 for i in (start, wall, end, finished))
                and wave['finished_ns'] <= start <= end <= finished <= latest, engine.upper() + '_SAMPLE_ORDER')
        offsets.extend((wall - end, wall - start))
    require(max(offsets) - min(offsets) <= 2_000_000, engine.upper() + '_CLOCK_DRIFT')
    return min(offsets), max(offsets)


def check_samples(samples, timing):
    offsets = sample_offsets(samples, timing, 'pebble')
    snapshots = []
    for sample in samples:
        values = parse_metrics(sample['lines'])
        if snapshots:
            prev = snapshots[-1]
            for chain, row in values.items():
                require(all(row[k] >= prev[chain][k] for k in COUNTERS), 'PEBBLE_COUNTER_REWIND')
                if chain in ACTIVE and sample['phase'].startswith('stable_'):
                    require(row['wal_written_bytes_total'] > prev[chain]['wal_written_bytes_total'],
                            'PEBBLE_NO_UPDATE')
        snapshots.append(values)
    return snapshots, offsets


def requests(report, step):
    for wave in report['waves']:
        if wave['stage'] != 'updating' or wave['step'] != step:
            continue
        for chain, state in wave['observations'].items():
            for row in state['rows']:
                yield chain, row['started_ns'], row['finished_ns']
                if chain == SOLANA:
                    yield chain, row['bound']['started_ns'], row['bound']['finished_ns']


def check_events(data, name, pid, offsets, samples, chain):
    require(data['schema_version'] == 1 and data['complete'] is True and data['database'] == name
            and data['pid'] == pid and data['memtable_bytes'] == 65536 and data['l0_threshold'] == 1
            and isinstance(data['events'], list), 'PEBBLE_EVENT_SOURCE')
    jobs, merges = set(), []
    moves = 0
    for event in data['events']:
        begin, end = event['start_unix_ns'], event['end_unix_ns']
        require(all(type(event[k]) is int and event[k] >= 0 for k in
                    ('job_id', 'start_unix_ns', 'end_unix_ns', 'duration_ns', 'input_tables',
                     'output_tables', 'input_bytes', 'output_bytes', 'output_level'))
                and 0 < begin < end and event['job_id'] not in jobs
                and event['success'] is True, 'PEBBLE_EVENT')
        jobs.add(event['job_id'])
        if event['reason'] == 'move':
            moves += 1
        elif (event['reason'] == 'default' and event['input_tables'] >= 2 and event['output_tables']
              and event['input_bytes'] and event['output_bytes'] and event['duration_ns']):
            # Use only the part of the callback interval common to every
            # measured wall/monotonic offset. This is not CPU execution time.
            left, right = begin - offsets[0], end - offsets[1]
            if left < right:
                merges.append((left, right))
    for sample, counters in samples:
        before = sum(e['end_unix_ns'] < sample['start_ns'] + offsets[0] for e in data['events'])
        through = sum(e['start_unix_ns'] <= sample['finished_ns'] + offsets[1] for e in data['events'])
        require(before <= counters[chain]['compactions_total'] <= through, 'PEBBLE_EVENT_COUNT')
    return dict(jobs=len(jobs), moves=moves, timed_merges=len(merges)), merges


def overlap(report, step, merges):
    advance, consumed = report['advances_ns'][step-1], report['consumed_ns'][step-1]
    return dict(step=step, **window_overlap(report, step, merges, advance, consumed))


def window_overlap(report, step, merges, advance, consumed):
    hits = {chain: 0 for chain in (*CHAINS, SOLANA)}
    for chain, start, end in requests(report, step):
        if any(max(start, advance, left) < min(end, consumed, right) for left, right in merges):
            hits[chain] += 1
    return dict(requests=sum(hits.values()), per_chain=hits)


def verify(directory, events=None):
    timing = audit(directory)
    report, sha = read(directory / 'report.json')
    require(sha == timing['report_sha256'] and timing['passed'], 'PEBBLE_REPORT')
    snapshots, offsets = check_samples(report['pebble'], timing)
    result = dict(scope='LOCAL_ARCHIVE_PEBBLE', production_ready=False, report_sha256=sha,
                  counters_verified=True, offset_range_ns=offsets, compaction_overlap_passed=None,
                  samples=dict(zip(PHASES, snapshots, strict=True)))
    if events is not None:
        by_chain, merges = {}, []
        for chain in CHAINS:
            name = chain.replace(':', '-')
            data, digest = read(events / (name + '.json'))
            stats, intervals = check_events(data, name, report['owner_pid'], offsets,
                                            zip(report['pebble'], snapshots, strict=True), chain)
            by_chain[chain] = dict(stats, sha256=digest)
            merges.extend(intervals)
        steps = [overlap(report, i, merges) for i in (1, 2)]
        result.update(events=by_chain, steps=steps, compaction_overlap_passed=all(s['requests'] for s in steps))
        if 'crash' in report:
            # A request spanning a boundary can appear in both windows.
            # Keep the whole-step count above deduplicated.
            bounds = [report['advances_ns'][0], report['crash']['signal_ns'],
                      report['stopped_ns'], report['consumed_ns'][0]]
            result['crash_windows'] = {
                phase: dict(start_ns=a, end_ns=b, **window_overlap(report, 1, merges, a, b))
                for phase, a, b in zip(('before_signal', 'stopping', 'after_exit'), bounds[:-1], bounds[1:], strict=True)}
    return result


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('directory', type=Path)
    cli.add_argument('--output', type=Path, required=True)
    cli.add_argument('--events', type=Path)
    args = cli.parse_args()
    result = verify(args.directory, args.events)
    with args.output.open('x') as stream:
        json.dump(result, stream, sort_keys=True)
    print(args.output, 'compaction_overlap_passed', result['compaction_overlap_passed'])
    return int(result['compaction_overlap_passed'] is False)


if __name__ == '__main__':
    raise SystemExit(main())
