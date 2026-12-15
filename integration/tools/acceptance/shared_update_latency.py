#!/usr/bin/env python3
"""Match eight-chain client waves to three Router logs across two block advances."""
import argparse
import hashlib
import json
from pathlib import Path

from grid_parity import parse_json, read, require
from quote_window_coverage import QUOTE_DIRECTIONS
from shared_evm_replay import common_window
from shared_replay_latency import SCOPE, SOLANA, identity, summary
from shared_update_quality import audit_quality


ACTIVE = {'evm:56', 'evm:8453'}
LOGS = dict(primary='dex-router.log', original='original/dex-router.log', rebuilt='rebuilt/dex-router.log')


def _traces(directory, router, descriptor):
    require(descriptor['path'] == LOGS[router], 'UPDATE_LOG_PATH')
    data = (directory / LOGS[router]).read_bytes()
    require(hashlib.sha256(data).hexdigest() == descriptor['sha256'], 'UPDATE_LOG_DIGEST')
    ids = set()
    for raw in data.splitlines():
        event = parse_json(raw)
        if event['event'] != 'quote_trace':
            continue
        row = event['fields']
        require(row['request_id'] and row['request_id'] not in ids, 'UPDATE_TRACE_DUPLICATE')
        ids.add(row['request_id'])
        duration = row['duration_ns']['total']
        require(type(duration) is int and duration > 0 and row['http_status'] == 200
                and row['verification'] == 'FAST' and row['outcome'] == 'success'
                and row['estimate'] is (row.get('quote_id') is None), 'UPDATE_TRACE_FAILURE')
        # Same wall-clock units. Never subtract the monotonic client
        # request times from an archived block timestamp.
        observed = event.get('timestamp_ms')
        block_time = row['snapshot_ref']['block'].get('timestamp_ms')
        require(type(observed) is type(block_time) is int and 0 < block_time <= observed < 1 << 64,
                'UPDATE_TRACE_TIME')
        yield dict(row, age_at_trace_ms=observed - block_time)


def _age_summary(rows):
    ages = sorted(row['age_at_trace_ms'] for row in rows)
    p50, p95, p99 = (ages[(len(ages) * p - 1) // 100] for p in (50, 95, 99))
    return dict(count=len(ages), p50_ms=p50, p95_ms=p95, p99_ms=p99, max_ms=ages[-1])


def _references(report):
    active = report['active']
    refs = {}
    for key in ACTIVE:
        refs[key] = [s['reference'] for s in active['snapshots'][key]]
        require(len(refs[key]) == len(active['views'][key]) == len(set(active['views'][key])) == 3,
                'UPDATE_VIEW_COUNT')
        for a, b in zip(refs[key], refs[key][1:]):
            block = b['block']
            require(block['parent_hash'] == a['block']['hash']
                    and block['number_or_slot'] == a['block']['number_or_slot'] + 1
                    and b == dict(a, block=block, journal_seq=a['journal_seq'] + 1), 'UPDATE_PARENT')
    return refs


def _expected(wave, refs, views, step, positions, fixed):
    observations = wave['observations']
    require(observations.keys() == SCOPE and wave['window'] == common_window(observations), 'UPDATE_WINDOW')
    expected, mixed = {}, []
    for key, state in observations.items():
        rows = state['rows']
        require(state['ready'] is True and len(rows) == 4 and state['reference']['block']['chain_key'] == key
                and {(r['kind'], r['zero_for_one']) for r in rows} == set(QUOTE_DIRECTIONS),
                'UPDATE_GRID')
        ref, view = state['reference'], state['view']
        if key not in ACTIVE:
            require(fixed.setdefault(key, ref) == ref, 'UPDATE_FIXED_REFERENCE')
        else:
            require((ref, view) == (rows[-1]['reference'], rows[-1]['view']), 'UPDATE_LAST_ROW')
        last, seen = 0, set()
        for row in rows:
            if key in ACTIVE:
                ref, view = row['reference'], row['view']
                require(ref in refs[key], 'UPDATE_UNKNOWN_REFERENCE')
                idx = refs[key].index(ref)
                require(step - int(wave['stage'] == 'updating') <= idx <= step and idx >= positions[key],
                        'UPDATE_REFERENCE_ORDER')
                positions[key] = idx
                seen.add(idx)
                if wave['router'] == 'primary':
                    require(view == views[key][idx], 'UPDATE_VIEW')
                quote = row['quote']
                require(quote['quoteViewId'] == view and quote['snapshotRef'] == ref
                        and quote['quoteId'] == row['quote_id'] and quote['requestHash'] == row['request_hash']
                        and quote['kind'] == row['kind'], 'UPDATE_BINDING')
            require(row['quote_id'], 'UPDATE_QUOTE_ID')
            calls = [(row['bound'] if key == SOLANA else row, row['request_hash'], row['quote_id'])]
            if key == SOLANA:
                calls.insert(0, (row, row['estimate_request_hash'], None))
            for timing, request_hash, quote_id in calls:
                start, end = timing['started_ns'], timing['finished_ns']
                require(type(start) is type(end) is int and last <= start < end
                        and end - start == timing['elapsed_ns'], 'UPDATE_INTERVAL')
                trace = identity(ref, view, row['kind'], request_hash, quote_id)
                require(trace not in expected, 'UPDATE_AMBIGUOUS_TRACE')
                expected[trace] = (start, end)
                last = end
        if len(seen) > 1:
            mixed.append(key)
    starts, ends = zip(*expected.values())
    return expected, min(starts), max(ends), mixed


def _overlap_summary(rows):
    def stats(samples):
        if not samples:
            return dict(count=0, p50_ns=None, p95_ns=None, p99_ns=None, passed=None,
                        repeated_requests=0, repeated_quote_ids=0)
        return summary(samples)

    groups = {key: [] for key in SCOPE}
    for row in rows:
        groups[row['snapshot_ref']['block']['chain_key']].append(row)
    overall = stats(rows)
    per_chain = {k: stats(v) for k, v in groups.items()}
    estimate = stats([r for r in groups[SOLANA] if r['estimate']])
    bound = stats([r for r in groups[SOLANA] if not r['estimate']])
    # No samples means no claim for that subgroup. Each advance itself
    # must overlap at least one request.
    passed = overall['passed'] is True and all(
        s['passed'] for s in (*per_chain.values(), estimate, bound) if s['count'])
    return dict(overall=overall, per_chain=per_chain, solana_estimate=estimate, solana_bound=bound,
                passed=passed)


def _stages(waves):
    yield 'primary', 'initial', 0
    yield 'original', 'initial', 0
    for step in (1, 2):
        count = sum(w['stage'] == 'updating' and w.get('step') == step for w in waves)
        require(count >= 2, 'UPDATE_LOAD_COUNT')
        for _ in range(count):
            yield 'primary', 'updating', step
        yield 'primary', 'stable', step
    for wave in waves:
        if wave['stage'] == 'rebuilding':
            yield 'primary', 'rebuilding', 2
    yield 'primary', 'restored', 2
    yield 'rebuilt', 'restored', 2


def audit(directory):
    report, report_hash = read(directory / 'report.json')
    logs = report['logs']
    require(report['passed'] is True and logs.keys() == LOGS.keys() and
            len({item['pid'] for item in logs.values()}) == 3 and
            len({item['state_directory'] for item in logs.values()}) == 3, 'UPDATE_REPORT')
    traces = {router: _traces(directory, router, item) for router, item in logs.items()}
    stopped, rebuilt = report['stopped_ns'], report['rebuilt_ns']
    first, second = report['advances_ns']
    consumed1, consumed2 = report['consumed_ns']
    require(all(type(t) is int and t >= 0 for t in (stopped, first, consumed1, second, consumed2, rebuilt))
            and stopped < first < consumed1 < second < consumed2 < rebuilt, 'UPDATE_ADVANCES')
    waves = report['waves']
    loaded = 'rebuild_ready_ns' in report
    ready = report.get('rebuild_ready_ns', rebuilt)
    require(loaded == any(w['stage'] == 'rebuilding' for w in waves)
            and (not loaded or type(ready) is int and rebuilt < ready), 'UPDATE_REBUILD_WINDOW')
    stages = list(_stages(waves))
    require(len(waves) == len(stages), 'UPDATE_WAVE_COUNT')
    prior_end = 0
    refs, fixed = _references(report), {}
    positions = dict.fromkeys(ACTIVE, 0)
    all_rows, updating, results = [], [], []
    overlaps = [[], []]
    rebuild_rows = []
    common_waves = 0
    for wave, (router, stage, step) in zip(waves, stages, strict=True):
        require(wave['stage'] == stage and wave['router'] == router
                and type(wave['step']) is int and wave['step'] == step, 'UPDATE_STAGE')
        expected, start, end, mixed = _expected(wave, refs, report['active']['views'], step, positions, fixed)
        require(prior_end <= start, 'UPDATE_WAVE_ORDER')
        if stage == 'initial':
            require(end <= stopped, 'UPDATE_INITIAL')
        elif stage == 'rebuilding':
            # The last dispatched batch may straddle readiness. Only count
            # waves with all eight clients in flight together before readiness.
            require(start >= rebuilt and prior_end < ready, 'UPDATE_REBUILD_ORDER')
            common_waves += wave['window']['started_ns'] < ready
        elif stage == 'restored':
            require(start >= ready, 'UPDATE_RESTORED')
        else:
            require(stopped <= start < end <= rebuilt, 'UPDATE_OUTAGE')
            if stage == 'stable':
                require(start >= report['consumed_ns'][step - 1], 'UPDATE_PREMATURE_STABLE')
            else:
                for key in ACTIVE:
                    for row in wave['observations'][key]['rows']:
                        if row['finished_ns'] <= report['advances_ns'][step - 1]:
                            require(row['reference'] == refs[key][step - 1], 'UPDATE_PREMATURE_REFERENCE')
                        if row['started_ns'] >= report['consumed_ns'][step - 1]:
                            require(row['reference'] == refs[key][step], 'UPDATE_LATE_REFERENCE')
        prior_end = end
        # Within a wave concurrent clients can finish in any order. Consume
        # exactly one trace per request, including estimates and cache hits.
        rows = []
        for _ in range(len(expected)):
            r = next(traces[router], None)
            require(r is not None, 'UPDATE_TRACE_MISMATCH')
            trace = identity(r['snapshot_ref'], r['quote_view_id'], r['kind'], r['requestHash'], r.get('quote_id'))
            require(trace in expected, 'UPDATE_TRACE_MISMATCH')
            left, right = expected.pop(trace)
            if stage == 'rebuilding' and left < ready and rebuilt < right:
                rebuild_rows.append(r)
            # Select by the client's HTTP interval, but report the matched
            # server duration. Touching endpoints do not count as overlap.
            for i, (advance, consumed) in enumerate(zip(report['advances_ns'], report['consumed_ns'], strict=True)):
                if left < consumed and advance < right:
                    overlaps[i].append(r)
            rows.append(r)
        all_rows.extend(rows)
        if stage == 'updating':
            updating.extend(rows)
        results.append(dict(router=router, stage=stage, step=step, started_ns=start, finished_ns=end,
                            mixed_chains=mixed, latency=summary(rows)))
    require(all(next(stream, None) is None for stream in traces.values()), 'UPDATE_EXTRA_TRACE')
    for step, advance in enumerate((first, second), 1):
        group = [r for r in results if r['stage'] == 'updating' and r['step'] == step]
        require(group[0]['finished_ns'] <= advance <= group[1]['started_ns']
                < report['consumed_ns'][step - 1], 'UPDATE_LOAD_SPAN')
    overall, during = summary(all_rows), summary(updating)
    groups = {k: [r for r in all_rows if r['snapshot_ref']['block']['chain_key'] == k]
              for k in sorted(SCOPE)}
    per_chain = {k: summary(rows) for k, rows in groups.items()}
    state_age = dict(scope='ARCHIVE_BLOCK_TO_QUOTE_TRACE', live_freshness_verified=False,
                     per_chain={k: _age_summary(rows) for k, rows in groups.items()})
    actual = _overlap_summary(overlaps[0] + overlaps[1])
    actual['steps'] = [dict(step=i + 1, advance_ns=report['advances_ns'][i],
                            consumed_ns=report['consumed_ns'][i],
                            advance_to_consumption_ns=report['consumed_ns'][i] - report['advances_ns'][i],
                            **_overlap_summary(group))
                       for i, group in enumerate(overlaps)]
    # rebuilt_ns precedes start(). The primary restored wave runs before
    # the rebuilt replica's first wave, so this is not process startup time.
    recovery = dict(original_stopped_ns=stopped, rebuild_start_ns=rebuilt,
                    rebuilt_wave_start_ns=results[-1]['started_ns'], rebuilt_wave_end_ns=prior_end,
                    rebuild_start_to_wave_end_ns=prior_end - rebuilt,
                    stopped_to_wave_end_ns=prior_end - stopped)
    quality = audit_quality(report)
    passed = (overall['passed'] and during['passed'] and actual['passed']
              and all(s['passed'] for s in actual['steps'])
              and all(s['passed'] for s in per_chain.values()) and quality['passed'] is True)
    if loaded:
        require(common_waves > 0, 'UPDATE_REBUILD_OVERLAP')
        overlap = _overlap_summary(rebuild_rows)
        recovery.update(rebuild_ready_ns=ready, rebuild_start_to_ready_ns=ready - rebuilt,
                        common_waves=common_waves, actual_overlap=overlap)
        passed = passed and overlap['passed']
    return dict(report_sha256=report_hash, overall=overall, during=during, during_scope='whole_updating_waves',
                actual_overlap=actual, per_chain=per_chain, state_age_ms=state_age,
                recovery=recovery, quality=quality, production_ready=False,
                waves=results, passed=passed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    directory = parser.add_mutually_exclusive_group(required=True)
    directory.add_argument('directory', nargs='?', type=Path)
    directory.add_argument('--directory', dest='root', type=Path)
    parser.add_argument('--output', type=Path)
    args = parser.parse_args()
    result = audit(args.root or args.directory)
    raw = json.dumps(result, sort_keys=True)
    if args.output:
        with args.output.open('x') as stream:
            stream.write(raw + '\n')
    print(raw)
    raise SystemExit(0 if result['passed'] else 1)


if __name__ == '__main__':
    main()
