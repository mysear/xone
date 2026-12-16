import hashlib
import json
from copy import deepcopy
from pathlib import Path
import signal
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_latency as latency


class UpdateLatencyTests(unittest.TestCase):
    def setUp(self):
        # Timing fixtures include identities only. Full quote replay is
        # exercised by the independent quality suite.
        quality = patch.object(latency, 'audit_quality', return_value=dict(passed=True))
        self.quality = quality.start()
        self.addCleanup(quality.stop)
        self.observed = 1100
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name)
        active = dict(snapshots={}, views={})
        for key in latency.ACTIVE:
            active['snapshots'][key] = [dict(reference=self.ref(key, i)) for i in range(3)]
            active['views'][key] = ['v0', 'v1', 'v2']
        self.logs = {k: [] for k in latency.LOGS}
        self.report = dict(passed=True, active=active, logs={}, waves=[], stopped_ns=29, rebuilt_ns=89,
                           advances_ns=[39, 69], consumed_ns=[42, 72])
        updates = [dict(stage='updating', step=step) for step in (1, 1, 2, 2)]
        for i, (router, stage, step) in enumerate(latency._stages(updates), 1):
            group = {}
            for key in latency.SCOPE:
                rows = []
                for pos, (kind, direction) in enumerate(latency.QUOTE_DIRECTIONS):
                    version = step if key in latency.ACTIVE else 0
                    if key in latency.ACTIVE and (i in (3, 6) or (i in (4, 7) and pos == 0)):
                        version -= 1
                    ref = self.ref(key, version)
                    view = f'v{version}'
                    uid = f'{key}-{pos}'
                    start = i * 10 + pos
                    row = dict(kind=kind, zero_for_one=direction, request_hash=uid, quote_id=uid,
                               started_ns=start, finished_ns=start + 1, elapsed_ns=1)
                    if key in latency.ACTIVE:
                        row.update(reference=ref, view=view, quote=dict(quoteId=uid, requestHash=uid,
                                   snapshotRef=ref, quoteViewId=view, kind=kind))
                    trace = dict(verification='FAST', outcome='success', http_status=200, duration_ns=dict(total=10),
                                 kind=kind, snapshot_ref=ref, quote_view_id=view)
                    log = self.logs[router]
                    if key == latency.SOLANA:
                        # Each Solana cell has an estimate followed by a bound quote.
                        row.update(estimate_request_hash='e' + uid, started_ns=start+pos, finished_ns=start+pos+1,
                                   bound=dict(started_ns=start+pos+1, finished_ns=start+pos+2, elapsed_ns=1))
                        log.append(dict(trace, estimate=True, requestHash='e'+uid, request_id=str(len(log))))
                    log.append(dict(trace, estimate=False, requestHash=uid, quote_id=uid, request_id=str(len(log))))
                    rows.append(row)
                group[key] = dict(ready=True, rows=rows, reference=ref, view=view)
            self.report['waves'].append(dict(router=router, stage=stage, step=step, observations=group,
                                              window=latency.common_window(group)))

    @staticmethod
    def ref(key, n):
        return dict(block=dict(chain_key=key, hash=str(n), parent_hash=str(n-1), number_or_slot=n,
                               timestamp_ms=1000+n), journal_seq=n)

    def audit(self, **options):
        for pid, (router, rows) in enumerate(self.logs.items(), 1):
            path = latency.LOGS[router]
            data = b''.join(json.dumps(dict(event='quote_trace', timestamp_ms=self.observed,
                                            fields=r)).encode() + b'\n' for r in rows)
            (self.path / path).parent.mkdir(exist_ok=True)
            (self.path / path).write_bytes(data)
            self.report['logs'][router] = dict(path=path, pid=pid, state_directory=router,
                                               sha256=hashlib.sha256(data).hexdigest())
        (self.path / 'report.json').write_text(json.dumps(self.report))
        return latency.audit(self.path, **options)

    def test_strict_updates_and_rebuild_match_single_requests(self):
        self.add_rebuild_load()
        self.logs['primary'][-72:-36] = reversed(self.logs['primary'][-72:-36])
        result = self.audit(require_eight_chain_overlap=True)
        self.assertTrue(result['passed'])
        eight = result['eight_chain_overlap']
        self.assertTrue(eight['required'])
        self.assertFalse(eight['server_concurrency_verified'])
        for group, index in zip([*eight['steps'], eight['rebuild']], [3, 6, 8], strict=True):
            self.assertEqual(group['interval_count'], 2)
            self.assertEqual(group['elapsed_ns'], 2)
            self.assertEqual(group['overall']['count'], 16)
            self.assertEqual(group['per_kind']['EXACT_IN']['count'], 16)
            self.assertIsNone(group['per_kind']['EXACT_OUT']['passed'])
            self.assertEqual(group['solana_bound']['count'], 1)
            self.assertEqual(group['solana_estimate']['count'], 1)
            for span in group['intervals']:
                self.assertEqual(span['wave_index'], index)
                self.assertEqual(span['request_ids'].keys(), latency.SCOPE)

    def test_touching_boundary_and_common_wave_outside_advance(self):
        # Seven chains start at 40, the last starts exactly at consumption.
        # The first common HTTP interval for this wave is too late.
        self.report['consumed_ns'][0] = 41
        wave = self.report['waves'][3]
        key = next(iter(latency.SCOPE - latency.ACTIVE - {latency.SOLANA}))
        for row in wave['observations'][key]['rows']:
            row['started_ns'] += 1
            row['finished_ns'] += 1
        wave['window'] = latency.common_window(wave['observations'])
        result = self.audit()
        self.assertTrue(result['passed'])
        self.assertFalse(result['eight_chain_overlap']['passed'])
        first, second = result['eight_chain_overlap']['steps']
        self.assertEqual(first['interval_count'], 0)
        self.assertEqual(first['overall']['count'], 0)
        self.assertTrue(second['passed'])
        self.assertFalse(self.audit(require_eight_chain_overlap=True)['passed'])

    def test_common_kind_requires_all_eight_even_in_rebuild(self):
        self.add_rebuild_load()
        result = self.audit(require_common_kind='EXACT_IN')
        self.assertTrue(result['passed'])
        self.assertTrue(result['eight_chain_overlap']['required'])
        self.assertEqual(result['eight_chain_overlap']['common_kind']['rebuild']['overall']['count'], 16)
        self.assertFalse(self.audit(require_common_kind='EXACT_OUT')['passed'])
        # One passive chain starts with ExactOut during rebuild. Both kinds
        # participate in an intersection, but neither covers all eight chains.
        key = next(iter(latency.SCOPE - latency.ACTIVE - {latency.SOLANA}))
        rows = self.report['waves'][-3]['observations'][key]['rows']
        for row, source in zip(rows[:2], rows[2:], strict=True):
            for field in ('kind', 'quote_id', 'request_hash'):
                row[field], source[field] = source[field], row[field]
        result = self.audit(require_common_kind='EXACT_IN')
        self.assertFalse(result['passed'])
        eight = result['eight_chain_overlap']
        self.assertTrue(eight['rebuild']['passed'])
        self.assertTrue(all(s['passed'] for s in eight['common_kind']['steps']))
        self.assertEqual(eight['common_kind']['rebuild']['interval_count'], 0)

    def test_sync_bound_start_places_advance_between_estimate_and_quotes(self):
        from shared_solana_case import bound_window
        self.report['sync_bound_start'] = True
        for index, wave in enumerate(self.report['waves']):
            obs = wave['observations']
            estimate = obs[latency.SOLANA]['rows'][0]
            shift = 2 if index in (3, 6) else 1
            estimate['started_ns'] -= shift
            estimate['finished_ns'] -= shift
            wave['window'] = bound_window(obs)
        result = self.audit(require_bound_overlap=True, require_common_kind='EXACT_IN')
        self.assertTrue(result['passed'])
        release = result['waves'][3]
        self.assertEqual((release['started_ns'], release['estimate_finished_ns'],
                          release['bound_started_ns']), (38, 39, 40))
        self.report['advances_ns'][0] = 38
        with self.assertRaisesRegex(ValueError, 'UPDATE_BOUND_ADVANCE'):
            self.audit()
        self.report['advances_ns'][0] = 39
        wave = self.report['waves'][3]
        wave['window']['started_ns'] -= 1
        with self.assertRaisesRegex(ValueError, 'UPDATE_WINDOW'):
            self.audit()

    def test_sync_bound_start_requires_boolean_and_estimate_before_release(self):
        for bad in (1, 'false', None):
            self.report['sync_bound_start'] = bad
            with self.assertRaisesRegex(ValueError, 'UPDATE_SYNC_BOUND_START'):
                self.audit()
        self.report['sync_bound_start'] = True
        self.report['waves'][0]['window'] = dict(started_ns=11, finished_ns=12, elapsed_ns=1)
        with self.assertRaisesRegex(ValueError, 'UPDATE_BOUND_ORDER'):
            self.audit()

    def test_estimates_alone_cannot_prove_bound_rebuild_overlap(self):
        self.add_rebuild_load()
        self.report['rebuild_ready_ns'] = 91
        legacy = self.audit(require_common_kind='EXACT_IN')
        self.assertTrue(legacy['passed'])
        self.assertNotIn('bound', legacy['eight_chain_overlap'])
        result = self.audit(require_bound_overlap=True)
        self.assertFalse(result['passed'])
        eight = result['eight_chain_overlap']
        self.assertTrue(eight['required'])
        self.assertTrue(eight['rebuild']['passed'])
        self.assertEqual(eight['bound']['rebuild']['interval_count'], 0)

    def test_common_kind_needs_bound_intersection_not_mixed_calls(self):
        self.add_rebuild_load()
        key = next(iter(latency.SCOPE - latency.ACTIVE - {latency.SOLANA}))
        rows = self.report['waves'][-3]['observations'][key]['rows']
        # [90,91) has all ExactIn but only the Solana estimate. In [91,92)
        # Solana has a quote while one other chain switches to ExactOut.
        for field in ('kind', 'zero_for_one', 'quote_id', 'request_hash'):
            rows[1][field], rows[2][field] = rows[2][field], rows[1][field]
        self.assertTrue(self.audit(require_bound_overlap=True)['passed'])
        result = self.audit(require_bound_overlap=True, require_common_kind='EXACT_IN')
        self.assertFalse(result['passed'])
        eight = result['eight_chain_overlap']
        self.assertTrue(eight['common_kind']['passed'])
        self.assertTrue(eight['bound']['rebuild']['passed'])
        self.assertEqual(eight['bound']['common_kind']['rebuild']['interval_count'], 0)

    @staticmethod
    def call(key, start, end, kind='EXACT_IN', ns=10):
        uid = f'{key}-{start}'
        return (0, start, end, dict(snapshot_ref=UpdateLatencyTests.ref(key, 1), kind=kind, request_id=uid,
                                    requestHash=uid, quote_id=uid, estimate=False, duration_ns=dict(total=ns)))

    def test_disjoint_intervals_clip_and_deduplicate_long_requests(self):
        calls = [self.call(k, 0, 10) for k in latency.SCOPE - {latency.SOLANA}]
        calls += [self.call(latency.SOLANA, 0, 3), self.call(latency.SOLANA, 6, 10, 'EXACT_OUT')]
        group = latency._eight_chain_overlap(calls, 1, 8)
        self.assertEqual(group['elapsed_ns'], 4)
        self.assertEqual(group['overall']['count'], 9)
        self.assertEqual(group['per_chain_kind'][latency.SOLANA]['EXACT_OUT']['count'], 1)
        self.assertEqual([(w['started_ns'], w['finished_ns']) for w in group['intervals']], [(1, 3), (6, 8)])

    def test_worker_window_collapsed_by_clock_uncertainty_is_empty(self):
        calls = [self.call(key, 0, 10) for key in latency.SCOPE]
        result = latency._eight_chain_overlap(calls, 4, 4)
        self.assertEqual(result['interval_count'], 0)
        self.assertFalse(result['passed'])

    def test_individual_direction_cannot_hide_under_fast_chain_percentile(self):
        calls = [self.call(k, i, i + 1) for k in latency.SCOPE for i in range(19)]
        calls += [self.call(k, 19, 20, 'EXACT_OUT', ns=201_000_000 if k == 'evm:56' else 1)
                  for k in latency.SCOPE]
        group = latency._eight_chain_overlap(calls, 0, 20)
        self.assertTrue(group['overall']['passed'])
        self.assertTrue(group['per_chain']['evm:56']['passed'])
        self.assertFalse(group['per_chain_kind']['evm:56']['EXACT_OUT']['passed'])
        self.assertFalse(group['passed'])

    def test_mixed_waves_and_repeated_requests(self):
        self.logs['primary'][:36] = reversed(self.logs['primary'][:36])
        result = self.audit()
        self.assertTrue(result['passed'])
        self.assertEqual(result['overall']['count'], 360)
        self.assertEqual(result['during']['count'], 144)
        self.assertEqual(result['per_chain'][latency.SOLANA]['count'], 80)
        self.assertEqual(set(result['waves'][3]['mixed_chains']), latency.ACTIVE)
        self.quality.assert_called_once_with(self.report)
        self.assertFalse(result['production_ready'])
        self.assertEqual(result['recovery'], dict(original_stopped_ns=29, rebuild_start_ns=89,
                         rebuilt_wave_start_ns=100, rebuilt_wave_end_ns=108,
                         rebuild_start_to_wave_end_ns=19, stopped_to_wave_end_ns=79))
        self.assertEqual([s['advance_to_consumption_ns'] for s in result['actual_overlap']['steps']], [3, 3])

    def distinct_capture(self):
        self.report['distinct_requests'] = True
        streams = {router: iter(log) for router, log in self.logs.items()}
        for number, wave in enumerate(self.report['waves']):
            stream = streams[wave['router']]
            for key, state in wave['observations'].items():
                for row in state['rows']:
                    if key == latency.SOLANA:
                        estimate = next(stream)
                        estimate['requestHash'] = row['estimate_request_hash'] = f'e-{number}-{row["request_hash"]}'
                    trace = next(stream)
                    uid = f'{number}-{row["request_hash"]}'
                    trace['requestHash'] = row['request_hash'] = uid
                    trace['quote_id'] = row['quote_id'] = 'q-' + uid
                    if key in latency.ACTIVE:
                        row['quote'].update(requestHash=uid, quoteId='q-' + uid)
        for log in self.logs.values():
            for row in log:
                row['duration_ns'] = dict(total=10, search=6, math=7, allocation=4)

    def test_distinct_requires_opt_in_and_checks_each_router(self):
        for value in [False, 1, 'true', None]:
            self.report['distinct_requests'] = value
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'UPDATE_DISTINCT_REQUESTS'):
                self.audit(require_distinct_requests=True)
        self.distinct_capture()
        result = self.audit(require_distinct_requests=True, require_eight_chain_overlap=True)
        self.assertTrue(result['passed'])
        self.assertTrue(result['distinct_requests'])
        self.assertEqual(result['overall']['repeated_requests'], 0)
        self.assertEqual(result['overall']['repeated_quote_ids'], 0)
        for router, rows in self.logs.items():
            for stage in ('search', 'math', 'allocation'):
                for bad in [True, 0, 11, '1', None]:
                    with self.subTest(router=router, stage=stage, bad=bad):
                        timing = rows[-1]['duration_ns']
                        with patch.dict(timing):
                            if bad is None:
                                del timing[stage]
                            else:
                                timing[stage] = bad
                            with self.assertRaisesRegex(ValueError, 'UPDATE_TRACE_WORK:' + stage):
                                self.audit()

    def timed_capture(self):
        self.distinct_capture()
        self.add_stage_times()

    def add_stage_times(self):
        for rows in self.logs.values():
            for row in rows:
                if row['estimate']:
                    continue
                row.update(view_attempts=1, metered_duration_ns=25)
                # Eleven disjoint one-nanosecond phases and one 12ns worker.
                row['duration_ns'] = dict(total=30, pre_meter=0, post_meter=5, view=1, admission=1,
                                           cache_lookup=1, prepare=1, queue=1, worker=12, resume=1,
                                           search=6, allocation=4, math=11, response=1, binding=1,
                                           cache_lock=1, publish=1, final_checks=1)

    def test_stage_timings_require_new_distinct_evidence_only_when_requested(self):
        with self.assertRaisesRegex(ValueError, 'UPDATE_DISTINCT_REQUESTS'):
            self.audit(require_stage_timings=True)
        self.distinct_capture()
        self.assertNotIn('stage_timings', self.audit())
        with self.assertRaisesRegex(ValueError, 'UPDATE_STAGE_ATTEMPTS'):
            self.audit(require_stage_timings=True)

    def test_stage_timings_partition_bound_calls_and_exclude_estimates(self):
        self.timed_capture()
        selected = [r for log in self.logs.values() for r in log if not r['estimate']
                    and r['snapshot_ref']['block']['chain_key'] == latency.SOLANA and r['kind'] == 'EXACT_OUT']
        self.assertEqual(len(selected), 20)
        for i, row in enumerate(selected):
            row['duration_ns'].update(total=30 + i, pre_meter=i)
        report = self.audit(require_stage_timings=True)
        self.assertTrue(report['passed'])
        groups = report['stage_timings']['per_chain']
        self.assertEqual(set(groups), set(latency.SCOPE))
        for group in groups.values():
            self.assertEqual(set(group), set(latency.KINDS))
            for entry in group.values():
                self.assertEqual(entry['count'], 20)
                self.assertEqual(entry['stages']['metered_remainder']['p99_ns'], 2)
                self.assertEqual(entry['stages']['worker_remainder']['p99_ns'], 2)
        solana = groups[latency.SOLANA]
        self.assertEqual(solana['EXACT_IN']['stages']['pre_meter']['p95_ns'], 0)
        self.assertEqual(solana['EXACT_OUT']['stages']['pre_meter'], dict(p50_ns=9, p95_ns=18, p99_ns=19))
        slow = solana['EXACT_OUT']['slowest']
        self.assertEqual(slow['router'], 'rebuilt')
        self.assertEqual(slow['request_id'], selected[-1]['request_id'])
        self.assertEqual(slow['duration_ns']['total'], 49)

    def test_stage_timings_reject_retry_missing_invalid_or_impossible_samples(self):
        self.timed_capture()
        row = self.logs['rebuilt'][-1]
        for name in ('view', 'admission', 'cache_lookup', 'prepare', 'queue', 'worker', 'resume',
                     'response', 'binding', 'cache_lock', 'publish', 'final_checks', 'pre_meter', 'post_meter'):
            with self.subTest(stage=name), patch.dict(row['duration_ns']):
                del row['duration_ns'][name]
                with self.assertRaisesRegex(ValueError, 'UPDATE_STAGE_TIME:' + name):
                    self.audit(require_stage_timings=True)
        for field, value, code in [
            ('view_attempts', True, 'ATTEMPTS'), ('view_attempts', 2, 'ATTEMPTS'),
            ('metered_duration_ns', 26, 'HTTP'), ('metered_duration_ns', 25.0, 'HTTP'),
            ('post_meter', 4, 'HTTP'), ('pre_meter', -1, 'TIME'),
            ('resume', 0, 'TIME'), ('publish', True, 'TIME'), ('binding', '1', 'TIME'),
            ('cache_lock', 5, 'SUM'), ('search', 9, 'WORKER'), ('math', 13, 'WORKER'),
        ]:
            target = row if field in row else row['duration_ns']
            with self.subTest(field=field, value=value), patch.dict(target, {field: value}):
                with self.assertRaisesRegex(ValueError, 'UPDATE_STAGE_' + code):
                    self.audit(require_stage_timings=True)

    def test_distinct_rejects_repeated_estimates_and_bound_requests_across_waves(self):
        self.distinct_capture()
        stream = self.logs['primary']
        for estimate, field, code in [(True, 'requestHash', 'REQUEST'),
                                      (False, 'requestHash', 'REQUEST'),
                                      (False, 'quote_id', 'QUOTE')]:
            first = next(r for r in stream if r['estimate'] is estimate)
            last = next(r for r in reversed(stream) if r['estimate'] is estimate)
            with self.subTest(estimate=estimate, field=field), patch.dict(last, {field: first[field]}):
                with self.assertRaisesRegex(ValueError, 'UPDATE_REPEATED_' + code):
                    self.audit()

    def add_rebuild_load(self, count=1):
        self.report['rebuild_ready_ns'] = 92
        waves = self.report['waves']
        for _ in range(count):
            wave = deepcopy(waves[-2])
            wave['stage'] = 'rebuilding'
            for restored in waves[-2:]:
                for state in restored['observations'].values():
                    for row in state['rows']:
                        for timing in [row, row['bound']] if 'bound' in row else [row]:
                            timing['started_ns'] += 10
                            timing['finished_ns'] += 10
                restored['window'] = latency.common_window(restored['observations'])
            waves.insert(-2, wave)
            log = self.logs['primary']
            for trace in log[-36:]:
                log.append(dict(trace, request_id=str(len(log))))

    def crash_capture(self):
        self.add_rebuild_load()
        self.distinct_capture()
        # Leave space for a signal inside [400, 410), exit at 408 and
        # fresh eight-chain calls in [410, 420) before first consumption.
        for wave in self.report['waves']:
            for state in wave['observations'].values():
                for row in state['rows']:
                    for timing in [row, row['bound']] if 'bound' in row else [row]:
                        for field in ('started_ns', 'finished_ns', 'elapsed_ns'):
                            timing[field] *= 10
            wave['window'] = latency.common_window(wave['observations'])
        self.report.update(advances_ns=[390, 690], consumed_ns=[420, 720], stopped_ns=408,
                           rebuilt_ns=890, rebuild_ready_ns=920,
                           crash=dict(pid=2, signal_ns=405, exit_code=-int(signal.SIGKILL)))

    def worker_capture(self):
        self.crash_capture()
        self.add_stage_times()
        self.report.update(advances_ns=[3900, 6900], consumed_ns=[4200, 7200], stopped_ns=4080,
                           rebuilt_ns=8900, rebuild_ready_ns=9200)
        self.report['crash']['signal_ns'] = 4050
        by_id = {r['quote_id']: r for r in self.logs['primary'] if not r['estimate']}
        for wave in self.report['waves']:
            for state in wave['observations'].values():
                for row in state['rows']:
                    for timing in [row, row['bound']] if 'bound' in row else [row]:
                        for field in ('started_ns', 'finished_ns', 'elapsed_ns'):
                            timing[field] *= 10
                    if wave['router'] == 'primary':
                        start = timing['started_ns'] + 10020
                        by_id[row['quote_id']]['worker_interval_ns'] = dict(start=start, end=start + 12)
            wave['window'] = latency.common_window(wave['observations'])
        return next(r for r in by_id.values() if r['worker_interval_ns']['start'] == 14120
                    and r['snapshot_ref']['block']['chain_key'] == latency.SOLANA)

    def test_primary_workers_must_overlap_not_just_clients(self):
        sample = self.worker_capture()
        opts = dict(require_worker_overlap=True, require_common_kind='EXACT_IN')
        result = self.audit(**opts)
        self.assertTrue(result['passed'])
        eight = result['eight_chain_overlap']
        self.assertTrue(eight['server_concurrency_verified'])
        worker = eight['worker']['common_kind']
        self.assertEqual(worker['after_stop']['elapsed_ns'], 12)
        self.assertEqual(worker['rebuild']['elapsed_ns'], 12)
        # The estimate overlaps, the actual bound worker only touches the others.
        sample['worker_interval_ns'] = dict(start=14132, end=14144)
        result = self.audit(**opts)
        self.assertFalse(result['passed'])
        eight = result['eight_chain_overlap']
        self.assertTrue(eight['bound']['passed'])
        self.assertFalse(eight['server_concurrency_verified'])
        self.assertFalse(eight['worker']['after_stop']['passed'])

    def test_worker_interval_requires_duration_and_common_clock(self):
        sample = self.worker_capture()
        for value in [None, dict(start=False, end=12), dict(start=-1, end=11),
                      dict(start=14120, end=14131), dict(start=14320, end=14332)]:
            sample['worker_interval_ns'] = value
            with self.subTest(value=value), self.assertRaisesRegex(ValueError, 'UPDATE_WORKER_'):
                self.audit(require_worker_overlap=True)

    def test_crash_requires_in_flight_and_new_calls_before_consumption(self):
        with self.assertRaisesRegex(ValueError, 'UPDATE_CRASH_REQUIRED'):
            self.audit(require_crash_during_update=True)
        self.crash_capture()
        result = self.audit(require_crash_during_update=True, require_eight_chain_overlap=True)
        self.assertTrue(result['passed'])
        crash = result['recovery']['crash']
        expected_ids = {r['request_id'] for r in self.logs['primary'] if r['requestHash'].startswith(
            ('3-', 'e-3-')) and r['requestHash'].endswith('-0')
            and (r['estimate'] or r['snapshot_ref']['block']['chain_key'] != latency.SOLANA)}
        self.assertEqual(len(expected_ids), 8)
        self.assertEqual(set(crash['in_flight_request_ids']), expected_ids)
        self.assertEqual(crash['after_stop']['interval_count'], 1)
        self.assertEqual(crash['after_stop']['intervals'][0]['started_ns'], 410)
        self.assertTrue(self.audit()['eight_chain_overlap']['required'])
        # Dropping the evidence cannot make a mid-update exit a normal stop.
        del self.report['crash']
        with self.assertRaisesRegex(ValueError, 'UPDATE_ADVANCES'):
            self.audit()

    def test_bound_calls_must_start_after_exit_even_for_common_kind(self):
        self.crash_capture()
        opts = dict(require_bound_overlap=True, require_common_kind='EXACT_IN')
        result = self.audit(**opts)
        self.assertTrue(result['passed'])
        bound = result['eight_chain_overlap']['bound']['common_kind']
        self.assertEqual(bound['after_stop']['intervals'][0]['started_ns'], 410)
        self.assertEqual(bound['after_stop']['solana_estimate']['count'], 0)
        self.assertEqual(bound['after_stop']['overall']['count'], 8)
        # [410,420) now straddles exit, [420,430) includes an estimate.
        self.report.update(stopped_ns=411, consumed_ns=[430, 720])
        result = self.audit(require_bound_overlap=True)
        self.assertFalse(result['passed'])
        self.assertTrue(result['recovery']['crash']['after_stop']['passed'])
        bound = result['eight_chain_overlap']['bound']
        self.assertTrue(bound['steps'][0]['passed'])
        self.assertEqual(bound['after_stop']['interval_count'], 0)
        # The next bound intersection [430,440) mixes both kinds.
        self.report['consumed_ns'][0] = 440
        self.assertTrue(self.audit(require_bound_overlap=True)['passed'])
        result = self.audit(**opts)
        self.assertFalse(result['passed'])
        bound = result['eight_chain_overlap']['bound']['common_kind']
        self.assertTrue(bound['steps'][0]['passed'])
        self.assertEqual(bound['after_stop']['interval_count'], 0)

    def test_crash_cannot_move_to_a_later_batch_before_consumption(self):
        self.crash_capture()
        # A third batch with the first stable snapshot, occupying [480, 496).
        extra = deepcopy(self.report['waves'][4])
        extra['stage'] = 'updating'
        for state in extra['observations'].values():
            for row in state['rows']:
                for call in [row, row['bound']] if 'bound' in row else [row]:
                    call['started_ns'] = 480 + (call['started_ns'] - 500) // 5
                    call['elapsed_ns'] = 2
                    call['finished_ns'] = call['started_ns'] + 2
        extra['window'] = latency.common_window(extra['observations'])
        self.report['waves'].insert(4, extra)
        log = self.logs['primary']
        log[108:108] = [dict(r, request_id='extra-' + r['request_id']) for r in log[108:144]]
        self.distinct_capture()
        self.report['consumed_ns'][0] = 486
        self.report['stopped_ns'] = 480
        self.assertTrue(self.audit()['passed'])
        # Both forgeries leave fresh post-exit calls before consumption.
        for sent, stopped in [(405, 481), (481, 482)]:
            self.report['crash']['signal_ns'] = sent
            self.report['stopped_ns'] = stopped
            with self.assertRaisesRegex(ValueError, 'UPDATE_CRASH_WAVE'):
                self.audit()

    def test_crash_rejects_forged_process_exit_and_timing(self):
        self.crash_capture()
        original = self.report['crash']
        for change in [dict(pid=1), dict(pid=3), dict(pid=2.0), dict(exit_code=0),
                       dict(exit_code=-15), dict(signal_ns=390), dict(signal_ns=408),
                       dict(signal_ns=405.0), dict(signal_ns=399), dict(signal_ns=400)]:
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, 'UPDATE_CRASH'):
                self.report['crash'] = dict(original, **change)
                self.audit()
        self.report['crash'] = original
        for stopped in [405, 420, 425]:
            self.report['stopped_ns'] = stopped
            with self.assertRaisesRegex(ValueError, 'UPDATE_CRASH'):
                self.audit()
        self.report['stopped_ns'] = 411
        with self.assertRaisesRegex(ValueError, 'UPDATE_CRASH_AFTER_STOP'):
            self.audit()
        self.report['stopped_ns'] = 408
        self.report['distinct_requests'] = False
        with self.assertRaisesRegex(ValueError, 'UPDATE_DISTINCT_REQUESTS'):
            self.audit()
        self.report['distinct_requests'] = True
        self.report.pop('rebuild_ready_ns')
        with self.assertRaisesRegex(ValueError, 'UPDATE_REBUILD_WINDOW'):
            self.audit()

    def test_rebuild_filters_by_http_intersection_and_checks_each_chain(self):
        self.add_rebuild_load()
        result = self.audit()
        self.assertTrue(result['passed'])
        self.assertEqual(result['overall']['count'], 396)
        self.assertEqual(result['during']['count'], 144)
        recovery = result['recovery']
        self.assertEqual(recovery['rebuild_start_to_ready_ns'], 3)
        self.assertEqual(recovery['common_waves'], 1)
        overlap = recovery['actual_overlap']
        self.assertEqual(overlap['overall']['count'], 16)
        self.assertEqual(overlap['solana_estimate']['count'], 1)
        self.assertEqual(overlap['solana_bound']['count'], 1)
        self.assertTrue(all(s['count'] == 2 for s in overlap['per_chain'].values()))
        batch = self.logs['primary'][-72:-36]
        # The first overlapping trace can be anywhere in the log slice.
        batch[0]['duration_ns'] = dict(total=201_000_000)
        self.logs['primary'][-72:-36] = reversed(batch)
        result = self.audit()
        chain = batch[0]['snapshot_ref']['block']['chain_key']
        self.assertTrue(result['per_chain'][chain]['passed'])
        self.assertFalse(result['recovery']['actual_overlap']['per_chain'][chain]['passed'])
        self.assertFalse(result['passed'])

    def test_rebuild_rejects_missing_or_invalid_ready_boundary(self):
        self.report['rebuild_ready_ns'] = 90
        with self.assertRaisesRegex(ValueError, 'UPDATE_REBUILD_WINDOW'):
            self.audit()
        self.add_rebuild_load()
        del self.report['rebuild_ready_ns']
        with self.assertRaisesRegex(ValueError, 'UPDATE_REBUILD_WINDOW'):
            self.audit()
        for ready in (None, False, 89, 91.0, 90, 101):
            self.report['rebuild_ready_ns'] = ready
            with self.subTest(ready=ready), self.assertRaisesRegex(ValueError, 'UPDATE_REBUILD|UPDATE_RESTORED'):
                self.audit()

    def test_rebuild_requires_common_window_and_stable_primary(self):
        self.add_rebuild_load()
        wave = self.report['waves'][-3]
        wave['router'] = 'rebuilt'
        with self.assertRaisesRegex(ValueError, 'UPDATE_STAGE'):
            self.audit()
        wave['router'] = 'primary'
        row = wave['observations']['evm:56']['rows'][0]
        row['reference'] = self.ref('evm:56', 1)
        with self.assertRaisesRegex(ValueError, 'UPDATE_REFERENCE_ORDER'):
            self.audit()

    def test_rebuild_rejects_extra_post_ready_batches(self):
        self.add_rebuild_load(2)
        with self.assertRaisesRegex(ValueError, 'UPDATE_REBUILD_ORDER'):
            self.audit()
        # The last batch could have been dispatched just before readiness.
        self.report['rebuild_ready_ns'] = 99
        recovery = self.audit()['recovery']
        self.assertEqual(recovery['common_waves'], 1)
        self.assertEqual(recovery['actual_overlap']['overall']['count'], 36)
        self.report['rebuild_ready_ns'] = 101
        recovery = self.audit()['recovery']
        self.assertEqual(recovery['common_waves'], 2)
        self.assertEqual(recovery['actual_overlap']['overall']['count'], 44)

    def test_state_age_uses_archived_block_and_trace_wall_clock(self):
        result = self.audit()['state_age_ms']
        self.assertFalse(result['live_freshness_verified'])
        self.assertEqual(result['per_chain']['evm:56'],
                         dict(count=40, p50_ms=99, p95_ms=100, p99_ms=100, max_ms=100))
        self.assertEqual(result['per_chain'][latency.SOLANA],
                         dict(count=80, p50_ms=100, p95_ms=100, p99_ms=100, max_ms=100))
        for self.observed in (1001, False, None, 1100.0):
            with self.subTest(timestamp=self.observed), self.assertRaisesRegex(ValueError, 'UPDATE_TRACE_TIME'):
                self.audit()

    def test_failed_quality_blocks_fast_replay(self):
        self.quality.return_value = dict(passed=False)
        result = self.audit()
        self.assertTrue(result['overall']['passed'])
        self.assertFalse(result['passed'])

    def test_slow_chain_during_one_advance_cannot_hide_in_aggregate(self):
        # One of two overlapping requests on this chain takes 201 ms.
        # The aggregate and the full 40-request chain series still pass.
        row = next(r for r in self.logs['primary'][72:108] if r['snapshot_ref']['block']['chain_key'] == 'evm:56')
        row['duration_ns'] = dict(total=201_000_000)
        result = self.audit()
        self.assertTrue(result['actual_overlap']['overall']['passed'])
        self.assertTrue(result['per_chain']['evm:56']['passed'])
        self.assertFalse(result['actual_overlap']['steps'][0]['per_chain']['evm:56']['passed'])
        self.assertFalse(result['passed'])

    def test_per_step_slow_group_fails_even_if_combined_group_passes(self):
        def sample(ns):
            return dict(snapshot_ref=self.ref('evm:56', 0), duration_ns=dict(total=ns),
                        estimate=False, requestHash='r', quote_id='id')
        slow = [sample(201_000_000)]
        self.assertTrue(latency._overlap_summary(slow + [sample(1)] * 19)['passed'])
        self.assertFalse(latency._overlap_summary(slow)['passed'])
        self.assertFalse(latency._overlap_summary([])['passed'])

    def test_per_chain_budget(self):
        self.logs['original'][0]['duration_ns']['total'] = 500_000_001
        result = self.audit()
        self.assertTrue(result['overall']['passed'])
        self.assertFalse(result['passed'])

    def test_only_http_intervals_that_intersect_the_update(self):
        self.report['consumed_ns'][0] = 41
        actual = self.audit()['actual_overlap']
        first, second = actual['steps']
        self.assertEqual(actual['overall']['count'], 24)
        self.assertEqual(first['overall']['count'], 8)
        self.assertEqual(first['solana_estimate']['count'], 1)
        self.assertEqual(first['solana_bound']['count'], 0)
        self.assertIsNone(first['solana_bound']['p99_ns'])
        self.assertEqual(second['overall']['count'], 16)
        self.assertEqual(second['solana_bound']['count'], 1)
        self.assertEqual(actual['per_chain']['evm:56']['count'], 3)

    def test_overlap_latency_uses_identity_not_log_order(self):
        # The third primary wave is the first one after advance. Move a
        # slow first request to the end of the log slice.
        batch = self.logs['primary'][72:108]
        batch[0]['duration_ns'] = dict(total=123456)
        self.logs['primary'][72:108] = reversed(batch)
        result = self.audit()
        self.assertEqual(result['actual_overlap']['overall']['p99_ns'], 123456)
        self.assertEqual(result['during']['p99_ns'], 10)

    def test_missing_trace(self):
        self.logs['rebuilt'].pop()
        with self.assertRaisesRegex(ValueError, 'UPDATE_TRACE_MISMATCH'):
            self.audit()

    def test_double_consumption(self):
        self.logs['primary'][1]['request_id'] = self.logs['primary'][0]['request_id']
        with self.assertRaisesRegex(ValueError, 'UPDATE_TRACE_DUPLICATE'):
            self.audit()

    def test_timing_or_reference_mismatch(self):
        self.report['advances_ns'][0] = 41
        with self.assertRaisesRegex(ValueError, 'UPDATE_LOAD_SPAN'):
            self.audit()
        self.report['advances_ns'][0] = 39
        state = self.report['waves'][3]['observations']['evm:56']
        state['rows'][2]['reference'] = state['rows'][0]['reference']
        with self.assertRaisesRegex(ValueError, 'UPDATE_REFERENCE_ORDER'):
            self.audit()
