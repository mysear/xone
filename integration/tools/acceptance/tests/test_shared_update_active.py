from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_active as active


class ActiveChecks(unittest.TestCase):
    def test_exact_out_first_keeps_both_directions_and_amounts(self):
        original = active._requests(active.BSC, {})
        ordered = active._requests(active.BSC, {}, exact_out_first=True)
        self.assertEqual([r['kind'] for r in ordered], ['EXACT_OUT'] * 2 + ['EXACT_IN'] * 2)
        self.assertEqual(ordered, original[1::2] + original[::2])
        self.assertEqual(original, active._requests(active.BSC, {}))

    def test_distinct_recipients_keep_the_four_archived_trades(self):
        requests = active._requests(active.BSC, {}, exact_out_first=True)
        for wave in (0, 1, 50):
            self.assertEqual(active.wave_requests(requests, wave),
                             [dict(req, recipient=f'0x{0xbeef + wave:040x}') for req in requests])
        self.assertEqual(active.wave_requests(requests), active._requests(active.BSC, {}, exact_out_first=True))
        for invalid in (False, -1, 1 << 160):
            with self.assertRaisesRegex(ValueError, 'ACTIVE_WAVE'):
                active.wave_requests(requests, invalid)

    @patch.object(active, 'timed_quote')
    def test_moving_chains_bind_each_observation_to_its_wave(self, timed):
        driver = active.Active.__new__(active.Active)
        driver.primary = 'router'
        keys = (active.BASE, active.BSC)
        driver.requests = {key: self.requests for key in keys}
        driver.snapshots = {key: self.snapshots for key in keys}
        driver.views = {key: self.views for key in keys}
        driver.observations = {key: [] for key in keys}
        timed.return_value = (dict(status=200, body=dict(snapshotRef=self.snapshots[0]['reference'],
                                  quoteViewId='previous', quoteId='q', requestHash='r', planHash='p')), {})
        for key in keys:
            for wave in (None, 0, 1):
                result = driver.observe(key, 'router', 'token', None, wave=wave)
                requests = active.wave_requests(self.requests, wave)
                self.assertEqual([c.args[2] for c in timed.call_args_list[-4:]], requests)
                self.assertEqual([r['request'] for r in result['rows']], requests)
                self.assertEqual(driver.observations[key][-1][2], wave)

    def setUp(self):
        self.snapshots = [dict(reference=dict(height=i), pools=[dict(token0='a')]) for i in range(2)]
        self.views = ['previous', 'new']
        self.requests = [dict(sellToken=t, kind=k) for t in ('a', 'b') for k in ('EXACT_IN', 'EXACT_OUT')]
        self.fills = [[(i + 1, n) for n in range(4)] for i in range(2)]

    def rows(self, indices):
        return [dict(request=req, quote=dict(quoteViewId=self.views[i]), view=self.views[i],
                     reference=self.snapshots[i]['reference'], zero_for_one=req['sellToken'] == 'a')
                for i, req in zip(indices, self.requests, strict=True)]

    def verify(self, rows):
        return active.verify_rows(rows, self.snapshots, self.views, self.requests, self.fills)

    @patch.object(active, 'verify_fills')
    def test_crossing_uses_per_response_state(self, verify):
        self.assertEqual(self.verify(self.rows([0, 0, 1, 1])), [0, 0, 1, 1])
        self.assertEqual([call.args[-1][0] for call in verify.call_args_list], [(1, 0), (1, 1), (2, 2), (2, 3)])

    @patch.object(active, 'verify_fills')
    def test_regression_or_unbound_view_fails(self, verify):
        with self.assertRaisesRegex(ValueError, 'REGRESSION'):
            self.verify(self.rows([0, 1, 0, 1]))
        rows = self.rows([0, 0, 1, 1])
        rows[2]['quote']['quoteViewId'] = rows[2]['view'] = 'previous'
        with self.assertRaisesRegex(ValueError, 'ACTIVE_VIEW'):
            self.verify(rows)

    def test_cannot_skip_unobserved_height(self):
        driver = active.Active.__new__(active.Active)
        driver.snapshots = {active.BASE: [{}], active.BSC: []}
        driver.index = 0
        with self.assertRaisesRegex(ValueError, 'UNOBSERVED'):
            driver.advance()
