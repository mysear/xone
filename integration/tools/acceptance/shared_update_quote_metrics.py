#!/usr/bin/env python3
"""Reconcile local FAST counters and histograms with the three Router trace streams."""
import argparse
from collections import Counter
import json
from pathlib import Path

from grid_parity import read, require
from shared_update_latency import LOGS, SCOPE, SOLANA, _traces, audit
from shared_update_pebble import collect_metrics


OUTCOMES = ('success', 'invalid', 'denied', 'rate_limited', 'busy', 'state', 'no_route',
            'deadline', 'verification', 'failed', 'cancelled')
BOUNDS_MS = (1, 5, 10, 25, 50, 100, 250, 500, 1000, 2000, 5000, 10000)
KINDS = ('EXACT_IN', 'EXACT_OUT')
PREFIXES = tuple('xone_quote_' + scope + metric for scope in ('', 'chain_')
                 for metric in ('mode_requests_total', 'mode_results_total', 'mode_duration_seconds_',
                                'quality_responses_total')) + (
    'xone_quote_requests_total', 'xone_quote_success_total', 'xone_quote_failed_total',
    'xone_quote_rate_limited_total')


def collect(name, url, process):
    require(process.poll() is None, 'QUOTE_METRICS_EXIT')
    sample = collect_metrics(url, name, 'quote')
    require(process.poll() is None, 'QUOTE_METRICS_EXIT')
    return dict(sample, pid=process.pid, lines=[s for s in sample['lines'] if s.startswith(PREFIXES)])


def seconds(micros):
    return f'{micros // 1000000}.{micros % 1000000:06d}'.rstrip('0').rstrip('.')


def mode_lines(prefix, labels, times):
    yield f'{prefix}mode_requests_total{{{labels}}} {len(times)}'
    for result in OUTCOMES:
        yield f'{prefix}mode_results_total{{{labels},result="{result}"}} {len(times) if result == "success" else 0}'
    histogram = prefix + 'mode_duration_seconds'
    # Buckets use unrounded elapsed times. Only the sum truncates each sample to microseconds.
    for ms in BOUNDS_MS:
        count = sum(t <= ms * 1000000 for t in times)
        yield f'{histogram}_bucket{{{labels},le="{seconds(ms * 1000)}"}} {count}'
    yield f'{histogram}_bucket{{{labels},le="+Inf"}} {len(times)}'
    yield f'{histogram}_count{{{labels}}} {len(times)}'
    yield f'{histogram}_sum{{{labels}}} {seconds(sum(t // 1000 for t in times))}'


def expected_lines(groups):
    all_times = []
    for chain, times in groups.items():
        labels = f'chain="{chain}",verification="FAST"'
        yield from mode_lines('xone_quote_chain_', labels, times)
        for kind in KINDS:
            yield f'xone_quote_chain_quality_responses_total{{{labels},kind="{kind}"}} {len(times) // 2}'
        all_times.extend(times)
    for mode in ('FAST', 'VERIFIED', 'INVALID'):
        yield from mode_lines('xone_quote_', f'verification="{mode}"', all_times if mode == 'FAST' else [])
    for kind in KINDS:
        yield f'xone_quote_quality_responses_total{{kind="{kind}"}} {len(all_times) // 2}'
    for field in ('requests', 'success', 'failed', 'rate_limited'):
        count = len(all_times) if field in ('requests', 'success') else 0
        yield f'xone_quote_{field}_total {count}'


def check_router(sample, name, pid, waves, traces):
    require(sample['phase'] == name and type(pid) is type(sample['pid']) is int and pid > 0 and sample['pid'] == pid
            and all(w['observations'][SOLANA]['router_pid'] == pid for w in waves), 'QUOTE_METRICS_PID')
    groups = {key: [] for key in SCOPE}
    kinds = Counter()
    for row in traces:
        key = row['snapshot_ref']['block']['chain_key']
        ns = row.get('metered_duration_ns')
        require(type(ns) is int and 0 < ns <= row['duration_ns']['total'], 'QUOTE_METRICS_TIME')
        groups[key].append(ns)
        kinds[key, row['kind']] += 1
    require(waves and kinds == Counter({(k, kind): len(waves) * (4 if k == SOLANA else 2)
                                       for k in SCOPE for kind in KINDS}), 'QUOTE_METRICS_GRID')
    # Compare a multiset so duplicate labels cannot overwrite a missing or tampered bucket.
    require(Counter(sample['lines']) == Counter(expected_lines(groups)), 'QUOTE_METRICS_MISMATCH')
    return dict(pid=pid, waves=len(waves), per_chain={key: len(times) for key, times in groups.items()})


def verify(directory):
    timing = audit(directory)
    report, sha = read(directory / 'report.json')
    require(timing['passed'] and timing['report_sha256'] == sha, 'QUOTE_METRICS_REPORT')
    samples = report['quote_metrics']
    require(samples.keys() == LOGS.keys(), 'QUOTE_METRICS_SAMPLES')
    routers = {}
    previous = 0
    for name in ('original', 'primary', 'rebuilt'):
        sample = samples[name]
        start, end = sample['start_ns'], sample['finished_ns']
        last = max(w['finished_ns'] for w in timing['waves'] if w['router'] == name)
        require(type(start) is type(end) is int and max(last, previous) <= start < end
                and (name != 'original' or end <= min(report['stopped_ns'], report['advances_ns'][0])),
                'QUOTE_METRICS_ORDER')
        previous = end
        log = report['logs'][name]
        waves = [w for w in report['waves'] if w['router'] == name]
        routers[name] = check_router(sample, name, log['pid'], waves, _traces(directory, name, log))
    return dict(scope='LOCAL_ARCHIVE_FAST_QUOTE_METRICS', production_ready=False, report_sha256=sha,
                requests=timing['overall']['count'], routers=routers, passed=True)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('directory', type=Path)
    cli.add_argument('--output', type=Path, required=True)
    args = cli.parse_args()
    result = verify(args.directory)
    with args.output.open('x') as stream:
        json.dump(result, stream, sort_keys=True)
    print(args.output, 'FAST requests', result['requests'])


if __name__ == '__main__':
    main()
