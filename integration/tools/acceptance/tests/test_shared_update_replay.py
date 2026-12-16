from concurrent.futures import Future, ThreadPoolExecutor
import json
from pathlib import Path
import sys
import tempfile
import threading
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_replay as replay


class UpdateReplayTest(unittest.TestCase):
    def test_distinct_capture_cannot_publish_before_trace_check(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            argv = ['shared_update_replay.py', '--distinct-requests', '--solana-case', 'cpmm',
                    '--word-sha256', 'a', '--bsc-sha256', 'b']
            for name in ('go-parser', 'router', 'solana-parser', 'reports', 'bsc-archive',
                         'base-directory', 'word-archive'):
                (root / name).touch()
                argv.extend(['--' + name, str(root / name)])
            out = root / 'capture'
            argv.extend(['--out', str(out)])
            with patch.object(sys, 'argv', argv), patch.object(replay, 'inputs', return_value=({}, {})), \
                    patch.object(replay, 'run', return_value={'distinct_requests': True}) as run, \
                    patch('shared_update_latency.audit_capture', side_effect=ValueError('bad trace')) as check:
                with self.assertRaisesRegex(ValueError, 'bad trace'):
                    replay.main()
            self.assertTrue(run.call_args.args[0].distinct_requests)
            check.assert_called_once_with(out, run.return_value, require_distinct_requests=True)
            self.assertFalse((out / 'report.json').exists())

    @patch('shared_evm_replay.free_port', return_value=19001)
    @patch('shared_evm_replay.subprocess.Popen')
    def test_only_update_router_gets_the_higher_local_limit(self, popen, _port):
        popen.return_value.poll.return_value = None
        for kwargs, expected in [({}, 1000), (dict(requests_per_minute=replay.ROUTER_REQUESTS_PER_MINUTE), 10000)]:
            with tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                with replay.service('router', 'dex-router', [], root, root, 'local', 'http://127.0.0.1:19002',
                                    **kwargs):
                    config = json.loads(Path(popen.call_args.args[0][-1]).read_text())
                    self.assertEqual(config['api']['requests_per_minute'], expected)
                    self.assertEqual(config['api']['listen'], '127.0.0.1:19001')
                with self.assertRaisesRegex(ValueError, 'SHARED_ROUTER_RATE_LIMIT'):
                    with replay.service('parser', 'chain-parser-go', [], root, root, 'local', requests_per_minute=10000):
                        self.fail('parser must keep its default')

    def test_each_quote_must_be_monotone_and_bound_to_the_current_step(self):
        blocks = {k: [dict(height=i, chain=k) for i in range(3)] for k in replay.MOVING}

        def observations(indices):
            return {k: dict(rows=[dict(reference=dict(block=blocks[k][i])) for i in indices]) for k in blocks}

        replay.verify_step(observations([0, 0, 1, 1]), blocks, 'updating', 1)
        replay.verify_step(observations([2] * 4), blocks, 'restored', 2)
        replay.verify_step(observations([2] * 4), blocks, 'rebuilding', 2)
        for indices, stage, step in [([1, 2, 1, 2], 'updating', 2), ([0, 1, 1, 2], 'updating', 2),
                                     ([1, 2, 2, 2], 'rebuilding', 2),
                                     ([0, 1, 1, 1], 'stable', 1), ([2] * 3, 'restored', 2)]:
            with self.assertRaisesRegex(ValueError, 'UPDATE_ORDER'):
                replay.verify_step(observations(indices), blocks, stage, step)

    def test_rebuild_waits_for_all_chains_while_primary_keeps_serving(self):
        report = dict(waves=[], rebuilt_ns=10)
        pending = Future()

        def batch(router, stage, step):
            self.assertEqual((router, stage, step), ('primary', 'rebuilding', 2))
            start = 11 + len(report['waves']) * 2
            report['waves'].append(dict(window=dict(started_ns=start, finished_ns=start + 1)))
            if len(report['waves']) == 2:
                pending.set_result(14)

        replay.rebuild_load(batch, None, report, SimpleNamespace(submit=lambda _: pending))
        self.assertEqual(len(report['waves']), 2)
        self.assertEqual(report['rebuild_ready_ns'], 14)

    def test_rebuild_rejects_boundary_contact_and_propagates_probe_failure(self):
        for start, finish in [(5, 10), (20, 21)]:
            pending = Future()
            report = dict(waves=[dict(window=dict(started_ns=11, finished_ns=19))], rebuilt_ns=10)

            def batch(*args):
                report['waves'].append(dict(window=dict(started_ns=start, finished_ns=finish)))
                pending.set_result(20)

            with self.assertRaisesRegex(ValueError, 'UPDATE_NO_REBUILD_OVERLAP'):
                replay.rebuild_load(batch, None, report, SimpleNamespace(submit=lambda _: pending))
        failed = Future()
        failed.set_exception(ValueError('bad baseline'))
        with self.assertRaisesRegex(ValueError, 'bad baseline'):
            replay.rebuild_load(self.fail, None, report, SimpleNamespace(submit=lambda _: failed))

    def test_rebuild_joins_probe_even_if_quotes_fail(self):
        release, joined = threading.Event(), threading.Event()

        def ready():
            self.assertTrue(release.wait(5))
            joined.set()

        def batch(*args):
            release.set()
            raise ValueError('batch failed')

        with ThreadPoolExecutor(max_workers=1) as waiter:
            with self.assertRaisesRegex(ValueError, 'batch failed'):
                replay.rebuild_load(batch, ready, dict(waves=[], rebuilt_ns=1), waiter)
            self.assertTrue(joined.is_set())

    def test_before_barrier_failure_does_not_advance(self):
        advanced = []

        def observe(key, before):
            if key == 1:
                raise ValueError('owner unavailable')
            before()

        with ThreadPoolExecutor(max_workers=8) as clients:
            with self.assertRaisesRegex(ValueError, 'owner unavailable'):
                replay.synced(clients, range(8), observe, lambda: advanced.append(True))
        self.assertEqual(advanced, [])

    def test_advance_occurs_at_second_wave_and_stable_waits_for_consumption(self):
        report = dict(advances_ns=[], consumed_ns=[])
        events = []
        active = SimpleNamespace(advance=lambda: events.append('advance'))

        def consume():
            self.assertIn('advance', events)
            events.append('consumed')

        with ThreadPoolExecutor(max_workers=8) as clients, ThreadPoolExecutor(max_workers=1) as waiter:
            def batch(router, stage, step, action=None):
                self.assertEqual((router, step), ('primary', 1))
                events.append(stage)

                def observe(key, before):
                    before()
                    return key

                replay.synced(clients, range(8), observe, action)

            replay.update(1, batch, active, consume, report, waiter)
        self.assertEqual(events[:3], ['updating', 'updating', 'advance'])
        self.assertEqual(events.count('advance'), 1)
        self.assertEqual(events[-1], 'stable')
        self.assertIn('consumed', events)
        self.assertLessEqual(report['advances_ns'][0], report['consumed_ns'][0])
