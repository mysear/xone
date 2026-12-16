#!/usr/bin/env python3
"""Match eight-chain client waves to three Router logs across two block advances."""
import argparse
import hashlib
import json
from pathlib import Path
import signal

from grid_parity import parse_json, read, require
from quote_window_coverage import QUOTE_DIRECTIONS
from shared_evm_replay import common_window
from shared_replay_latency import SCOPE, SOLANA, identity, summary
from shared_update_quality import audit_quality


ACTIVE = {'evm:56', 'evm:8453'}
KINDS = ('EXACT_IN', 'EXACT_OUT')
LOGS = dict(primary='dex-router.log', original='original/dex-router.log', rebuilt='rebuilt/dex-router.log')
METERED_STAGES = ('view', 'admission', 'cache_lookup', 'prepare', 'queue', 'worker', 'resume',
                  'response', 'binding', 'cache_lock', 'publish', 'final_checks')


def _traces(directory, router, descriptor, *, distinct=False):
    require(descriptor['path'] == LOGS[router], 'UPDATE_LOG_PATH')
    data = (directory / LOGS[router]).read_bytes()
    require(hashlib.sha256(data).hexdigest() == descriptor['sha256'], 'UPDATE_LOG_DIGEST')
    ids = set()
    requests, quotes = set(), set()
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
        if distinct:
            # The request digest is bound before cache lookup or single-flight
            # joining. Also require actual work, not just distinct identities.
            request = row.get('requestHash')
            require(isinstance(request, str) and request and request not in requests,
                    'UPDATE_REPEATED_REQUEST')
            requests.add(request)
            if not row['estimate']:
                quote = row['quote_id']
                require(isinstance(quote, str) and quote and quote not in quotes,
                        'UPDATE_REPEATED_QUOTE')
                quotes.add(quote)
            # Math is nested in search/allocation. These times are not additive.
            for stage in ('search', 'math', 'allocation'):
                elapsed = row['duration_ns'].get(stage)
                require(type(elapsed) is int and 0 < elapsed <= duration, 'UPDATE_TRACE_WORK:' + stage)
        # Same wall-clock units. Never subtract the monotonic client
        # request times from an archived block timestamp.
        observed = event.get('timestamp_ms')
        block_time = row['snapshot_ref']['block'].get('timestamp_ms')
        require(type(observed) is type(block_time) is int and 0 < block_time <= observed < 1 << 64,
                'UPDATE_TRACE_TIME')
        yield dict(row, age_at_trace_ms=observed - block_time, trace_router=router)


def _stage_sample(row):
    # The single-attempt FAST path has no concurrent workers or retries.
    # Compute residuals per call, never by subtracting unrelated percentiles.
    attempts = row.get('view_attempts')
    require(type(attempts) is int and attempts == 1, 'UPDATE_STAGE_ATTEMPTS')
    durations = row['duration_ns']
    sample = {}
    for name in (*METERED_STAGES, 'search', 'math', 'allocation', 'total', 'pre_meter', 'post_meter'):
        value = durations.get(name)
        minimum = 0 if name in ('pre_meter', 'post_meter') else 1
        require(type(value) is int and minimum <= value < 1 << 64, 'UPDATE_STAGE_TIME:' + name)
        sample[name] = value
    metered = row.get('metered_duration_ns')
    require(type(metered) is int and metered > 0 and
            sample['pre_meter'] + metered + sample['post_meter'] == sample['total'], 'UPDATE_STAGE_HTTP')
    sample['metered'] = metered
    sample['metered_remainder'] = metered - sum(sample[name] for name in METERED_STAGES)
    require(sample['metered_remainder'] >= 0, 'UPDATE_STAGE_SUM')
    # Math can overlap both search and allocation. Neither math nor the
    # worker's children are a second contribution to the metered total.
    sample['worker_remainder'] = sample['worker'] - sample['search'] - sample['allocation']
    require(sample['worker_remainder'] >= 0 and sample['math'] <= sample['worker'], 'UPDATE_STAGE_WORKER')
    return sample


def _stage_timings(groups):
    def stats(values):
        times = sorted(values)
        return {f'p{p}_ns': times[(len(times) * p - 1) // 100] for p in (50, 95, 99)}

    def summarize(rows, kind):
        calls = [(row, _stage_sample(row)) for row in rows if row['kind'] == kind and not row['estimate']]
        require(calls, 'UPDATE_STAGE_MISSING_KIND')
        slow, sample = max(calls, key=lambda pair: pair[1]['total'])
        return dict(count=len(calls), stages={k: stats(s[k] for _, s in calls) for k in sample},
                    slowest=dict(router=slow['trace_router'], request_id=slow['request_id'], duration_ns=sample))

    return dict(scope='DISTINCT_BOUND_FAST_SINGLE_ATTEMPT', metered_stages=METERED_STAGES,
                per_chain={key: {kind: summarize(rows, kind) for kind in KINDS} for key, rows in groups.items()})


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


def _expected(wave, refs, views, step, positions, fixed, *, sync_bound_start=False):
    observations = wave['observations']
    require(observations.keys() == SCOPE, 'UPDATE_WINDOW')
    if sync_bound_start:
        from shared_solana_case import bound_window
        window = bound_window(observations)
    else:
        window = common_window(observations)
    require(wave['window'] == window, 'UPDATE_WINDOW')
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


def _stats(samples):
    if not samples:
        return dict(count=0, p50_ns=None, p95_ns=None, p99_ns=None, passed=None,
                    repeated_requests=0, repeated_quote_ids=0)
    return summary(samples)


def _overlap_summary(rows):
    groups = {key: [] for key in SCOPE}
    for row in rows:
        groups[row['snapshot_ref']['block']['chain_key']].append(row)
    overall = _stats(rows)
    per_chain = {k: _stats(v) for k, v in groups.items()}
    estimate = _stats([r for r in groups[SOLANA] if r['estimate']])
    bound = _stats([r for r in groups[SOLANA] if not r['estimate']])
    # No samples means no claim for that subgroup. Each advance itself
    # must overlap at least one request.
    passed = overall['passed'] is True and all(
        s['passed'] for s in (*per_chain.values(), estimate, bound) if s['count'])
    return dict(overall=overall, per_chain=per_chain, solana_estimate=estimate, solana_bound=bound,
                passed=passed)


def _worker_clock(calls):
    # On this host the primary Router and the HTTP clients both use
    # monotonic nanoseconds, with unrelated origins. Every successful
    # single-attempt worker lies within its metered request. Intersect the
    # possible client-minus-worker offsets, never mixing Router processes.
    lower, upper = [], []
    for _, left, right, row in calls:
        interval = row.get('worker_interval_ns')
        require(row['trace_router'] == 'primary' and not row['estimate']
                and type(interval) is dict and interval.keys() == {'start', 'end'}
                and all(type(v) is int and 0 <= v < 1 << 64 for v in interval.values()),
                'UPDATE_WORKER_INTERVAL')
        sample = _stage_sample(row)
        require(interval['end'] - interval['start'] == sample['worker']
                and sample['total'] <= right - left, 'UPDATE_WORKER_DURATION')
        lower.append(left + sample['pre_meter'] - interval['start'])
        upper.append(right - sample['post_meter'] - interval['end'])
    require(lower and max(lower) <= min(upper), 'UPDATE_WORKER_CLOCK')
    return max(lower), min(upper)


def _eight_chain_overlap(calls, start, end):
    # Calls belong to the primary Router. Each chain issues serial requests
    # within a wave and _expected plus audit exclude overlap between waves.
    # A request can span multiple consecutive or disjoint eight-way intervals.
    events = []
    for i, (_, left, right, _) in enumerate(calls):
        if start < end and left < end and start < right:
            events.extend(((max(start, left), True, i), (min(end, right), False, i)))
    active, matched, intervals = {}, {}, []
    previous = start
    # Process finishes before starts at identical timestamps for [left, right).
    for now, entering, i in sorted(events):
        if previous < now and active.keys() == SCOPE:
            matched.update((r['request_id'], r) for r in active.values())
            intervals.append(dict(wave_index=calls[i][0], started_ns=previous, finished_ns=now,
                                  request_ids={k: r['request_id'] for k, r in active.items()}))
        _, _, _, row = calls[i]
        key = row['snapshot_ref']['block']['chain_key']
        if entering:
            require(key not in active, 'UPDATE_CHAIN_CONCURRENCY')
            active[key] = row
        else:
            del active[key]
        previous = now

    def by_kind(rows):
        return {kind: _stats([r for r in rows if r['kind'] == kind]) for kind in KINDS}

    rows = list(matched.values())
    stats = _overlap_summary(rows)
    kinds = by_kind(rows)
    cells = {k: by_kind([r for r in rows if r['snapshot_ref']['block']['chain_key'] == k]) for k in SCOPE}
    groups = [*kinds.values(), *(v for group in cells.values() for v in group.values())]
    stats['passed'] = stats['passed'] and all(g['passed'] for g in groups if g['count'])
    return dict(started_ns=start, finished_ns=end, intervals=intervals, interval_count=len(intervals),
                elapsed_ns=sum(w['finished_ns'] - w['started_ns'] for w in intervals),
                per_kind=kinds, per_chain_kind=cells, **stats)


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


def audit(directory, *, require_eight_chain_overlap=False, require_common_kind=None,
          require_bound_overlap=False, require_worker_overlap=False,
          require_distinct_requests=False, require_stage_timings=False, require_crash_during_update=False):
    report, report_hash = read(directory / 'report.json')
    result = audit_capture(directory, report, require_eight_chain_overlap=require_eight_chain_overlap,
                           require_common_kind=require_common_kind,
                           require_bound_overlap=require_bound_overlap,
                           require_worker_overlap=require_worker_overlap,
                           require_distinct_requests=require_distinct_requests,
                           require_stage_timings=require_stage_timings,
                           require_crash_during_update=require_crash_during_update)
    return dict(report_sha256=report_hash, **result)


def audit_capture(directory, report, *, require_eight_chain_overlap=False, require_common_kind=None,
                  require_bound_overlap=False, require_worker_overlap=False,
                  require_distinct_requests=False, require_stage_timings=False, require_crash_during_update=False):
    require_stage_timings |= require_worker_overlap
    require_bound_overlap |= require_worker_overlap
    crashed = 'crash' in report
    require(not require_crash_during_update or crashed, 'UPDATE_CRASH_REQUIRED')
    sync_bound_start = report.get('sync_bound_start', False)
    require(type(sync_bound_start) is bool, 'UPDATE_SYNC_BOUND_START')
    distinct = report.get('distinct_requests', False)
    require(type(distinct) is bool and (not (crashed or require_distinct_requests or require_stage_timings) or distinct),
            'UPDATE_DISTINCT_REQUESTS')
    logs = report['logs']
    require(report['passed'] is True and logs.keys() == LOGS.keys() and
            len({item['pid'] for item in logs.values()}) == 3 and
            len({item['state_directory'] for item in logs.values()}) == 3, 'UPDATE_REPORT')
    traces = {router: _traces(directory, router, item, distinct=distinct) for router, item in logs.items()}
    stopped, rebuilt = report['stopped_ns'], report['rebuilt_ns']
    first, second = report['advances_ns']
    consumed1, consumed2 = report['consumed_ns']
    require(all(type(t) is int and t >= 0 for t in (stopped, first, consumed1, second, consumed2, rebuilt))
            and first < consumed1 < second < consumed2 < rebuilt
            and (crashed or stopped < first), 'UPDATE_ADVANCES')
    waves = report['waves']
    loaded = 'rebuild_ready_ns' in report
    ready = report.get('rebuild_ready_ns', rebuilt)
    require(loaded == any(w['stage'] == 'rebuilding' for w in waves)
            and (not loaded or type(ready) is int and rebuilt < ready), 'UPDATE_REBUILD_WINDOW')
    if crashed:
        crash = report['crash']
        require(loaded and isinstance(crash, dict) and crash.keys() == {'pid', 'signal_ns', 'exit_code'}
                and all(type(v) is int for v in crash.values())
                and all(type(item['pid']) is int and item['pid'] > 0 for item in logs.values())
                and crash['pid'] == logs['original']['pid'] and crash['exit_code'] == -signal.SIGKILL
                and first < crash['signal_ns'] < stopped < consumed1, 'UPDATE_CRASH')
    stages = list(_stages(waves))
    require(len(waves) == len(stages), 'UPDATE_WAVE_COUNT')
    prior_end = 0
    refs, fixed = _references(report), {}
    positions = dict.fromkeys(ACTIVE, 0)
    all_rows, updating, results = [], [], []
    overlaps = [[], []]
    rebuild_rows = []
    calls = []
    common_waves = 0
    for wave, (router, stage, step) in zip(waves, stages, strict=True):
        require(wave['stage'] == stage and wave['router'] == router
                and type(wave['step']) is int and wave['step'] == step, 'UPDATE_STAGE')
        expected, start, end, mixed = _expected(wave, refs, report['active']['views'], step, positions, fixed,
                                               sync_bound_start=sync_bound_start)
        if sync_bound_start:
            # The first Solana estimate finishes before release of the
            # eight bound clients. Keep it in the full wave for ordering.
            first_rows = {key: obs['rows'][0] for key, obs in wave['observations'].items()}
            bound_start = min((row['bound'] if key == SOLANA else row)['started_ns']
                              for key, row in first_rows.items())
            estimate_end = wave['observations'][SOLANA]['rows'][0]['finished_ns']
            require(estimate_end <= bound_start, 'UPDATE_BOUND_ORDER')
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
            before_exit = crashed and stage == 'updating' and step == 1
            require((before_exit or stopped <= start) and start < end <= rebuilt, 'UPDATE_OUTAGE')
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
            if stage in ('updating', 'rebuilding'):
                calls.append((len(results), left, right, r))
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
        if sync_bound_start:
            results[-1].update(bound_started_ns=bound_start, estimate_finished_ns=estimate_end)
    require(all(next(stream, None) is None for stream in traces.values()), 'UPDATE_EXTRA_TRACE')
    for step, advance in enumerate((first, second), 1):
        group = [r for r in results if r['stage'] == 'updating' and r['step'] == step]
        if sync_bound_start:
            require(group[1]['estimate_finished_ns'] <= advance, 'UPDATE_BOUND_ADVANCE')
        release_start = group[1].get('bound_started_ns', group[1]['started_ns'])
        require(group[0]['finished_ns'] <= advance <= release_start
                < report['consumed_ns'][step - 1], 'UPDATE_LOAD_SPAN')
        if crashed and step == 1:
            # The second batch releases the kill task, then joins it before
            # another batch can start. Validate that exact batch even when a
            # later batch also overlaps the first consumption window.
            require(release_start < crash['signal_ns'] < group[1]['finished_ns']
                    and (len(group) == 2 or stopped <= group[2]['started_ns']), 'UPDATE_CRASH_WAVE')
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
    def fresh_overlap(samples, overlap=_eight_chain_overlap):
        # A call straddling SIGKILL proves traffic at the signal, not a new
        # request after exit. Select by start time before clipping intervals.
        fresh = [call for call in samples if call[1] >= stopped]
        return overlap(fresh, stopped, consumed1)

    if crashed:
        in_flight = [r for _, left, right, r in calls if left < crash['signal_ns'] < right]
        require(in_flight, 'UPDATE_CRASH_IN_FLIGHT')
        after_stop = fresh_overlap(calls)
        require(after_stop['interval_count'] > 0, 'UPDATE_CRASH_AFTER_STOP')
        recovery['crash'] = dict(**crash, in_flight_request_ids=[r['request_id'] for r in in_flight],
                                 in_flight=_overlap_summary(in_flight), after_stop=after_stop)
        passed = passed and recovery['crash']['in_flight']['passed'] and after_stop['passed']

    def windows(samples, *, bound=False, overlap=_eight_chain_overlap):
        steps = [dict(step=i, **overlap(samples, start, finish))
                 for i, (start, finish) in enumerate(((first, consumed1), (second, consumed2)), 1)]
        result = dict(steps=steps, passed=all(s['passed'] for s in steps))
        if loaded:
            result['rebuild'] = overlap(samples, rebuilt, ready)
            result['passed'] = result['passed'] and result['rebuild']['passed']
        if bound and crashed:
            result['after_stop'] = fresh_overlap(samples, overlap)
            result['passed'] = result['passed'] and result['after_stop']['passed']
        return result

    if require_common_kind is not None:
        require(require_common_kind in KINDS, 'UPDATE_COMMON_KIND')

    def coverage(samples, **options):
        result = windows(samples, **options)
        if require_common_kind is not None:
            # Recompute intersections after filtering. Per-kind counts in a
            # mixed intersection cannot establish a simultaneous common kind.
            selected = [call for call in samples if call[3]['kind'] == require_common_kind]
            result['common_kind'] = dict(kind=require_common_kind, **windows(selected, **options))
            result['passed'] = result['passed'] and result['common_kind']['passed']
        return result

    eight = dict(scope='SIMULTANEOUS_CLIENT_HTTP_INTERVALS', server_concurrency_verified=False,
                 latency_source='MATCHED_ROUTER_TRACE',
                 required=crashed or require_eight_chain_overlap or require_bound_overlap or require_common_kind is not None,
                 **coverage(calls))
    if require_bound_overlap:
        bound_calls = [call for call in calls if not call[3]['estimate']]
        eight['bound'] = coverage(bound_calls, bound=True)
        eight['passed'] = eight['passed'] and eight['bound']['passed']
    if require_worker_overlap:
        low, high = _worker_clock(bound_calls)

        def worker_overlap(samples, start, finish):
            # Retain only worker instants inside the client window under
            # every feasible offset. Freshness above still uses HTTP starts.
            spans = [(i, row['worker_interval_ns']['start'], row['worker_interval_ns']['end'], row)
                     for i, _, _, row in samples]
            left, right = start - low, finish - high
            return _eight_chain_overlap(spans, left, max(left, right))

        evidence = coverage(bound_calls, bound=True, overlap=worker_overlap)
        eight['worker'] = dict(scope='PRIMARY_MONOTONIC_WORKER_INTERVALS', pid=logs['primary']['pid'],
                               client_minus_worker_ns=dict(min=low, max=high), **evidence)
        eight['server_concurrency_verified'] = evidence['passed']
        eight['passed'] = eight['passed'] and evidence['passed']
    if eight['required']:
        passed = passed and eight['passed']
    result = dict(distinct_requests=distinct, overall=overall, during=during, during_scope='whole_updating_waves',
                  actual_overlap=actual, eight_chain_overlap=eight, per_chain=per_chain, state_age_ms=state_age,
                  recovery=recovery, quality=quality, production_ready=False,
                  waves=results, passed=passed)
    if require_stage_timings:
        result['stage_timings'] = _stage_timings(groups)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    directory = parser.add_mutually_exclusive_group(required=True)
    directory.add_argument('directory', nargs='?', type=Path)
    directory.add_argument('--directory', dest='root', type=Path)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--require-distinct-requests', action='store_true',
                        help='Require a distinct-request capture with fresh search, math and allocation per call.')
    parser.add_argument('--require-crash-during-update', action='store_true',
                        help='Require the original Router to exit by SIGKILL during first-update traffic, '
                             'then fresh eight-chain overlap before consumption and during update 2 and rebuild.')
    parser.add_argument('--require-stage-timings', action='store_true',
                        help='Require stage accounting for all single-attempt bound FAST quotes. '
                             'Implies --require-distinct-requests.')
    parser.add_argument('--require-eight-chain-overlap', action='store_true',
                        help='Require simultaneous HTTP calls on all eight chains during each advance and '
                             'any loaded rebuild, and passing FAST latency for the matched requests.')
    parser.add_argument('--require-common-kind', choices=KINDS,
                        help='Also require eight-chain overlap for this kind alone in each window. '
                             'Implies --require-eight-chain-overlap.')
    parser.add_argument('--require-bound-overlap', action='store_true',
                        help='Require eight-chain HTTP overlap without estimates during each advance, '
                             'any loaded rebuild and fresh traffic after a crash before consumption. '
                             'Also applies to --require-common-kind when selected.')
    parser.add_argument('--require-worker-overlap', action='store_true',
                        help='Require overlapping primary Router workers for bound quotes in every window. '
                             'Implies --require-bound-overlap and --require-stage-timings.')
    args = parser.parse_args()
    result = audit(args.root or args.directory, require_eight_chain_overlap=args.require_eight_chain_overlap,
                   require_common_kind=args.require_common_kind, require_distinct_requests=args.require_distinct_requests,
                   require_stage_timings=args.require_stage_timings,
                   require_bound_overlap=args.require_bound_overlap, require_worker_overlap=args.require_worker_overlap,
                   require_crash_during_update=args.require_crash_during_update)
    raw = json.dumps(result, sort_keys=True)
    if args.output:
        with args.output.open('x') as stream:
            stream.write(raw + '\n')
    print(raw)
    raise SystemExit(0 if result['passed'] else 1)


if __name__ == '__main__':
    main()
