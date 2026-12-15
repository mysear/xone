from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_replay as replay


class UpdateReplayTest(unittest.TestCase):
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
        for indices, stage, step in [([1, 2, 1, 2], 'updating', 2), ([0, 1, 1, 2], 'updating', 2),
                                     ([0, 1, 1, 1], 'stable', 1), ([2] * 3, 'restored', 2)]:
            with self.assertRaisesRegex(ValueError, 'UPDATE_ORDER'):
                replay.verify_step(observations(indices), blocks, stage, step)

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
