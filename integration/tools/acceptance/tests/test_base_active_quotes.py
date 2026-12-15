from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import base_active_quotes as follow


class BaseActiveQuotesTest(unittest.TestCase):
    def test_uncovered_requests_never_accept_a_partial_quote(self):
        pool = dict(token0='A', token1='B', slipstream_context=self.state)
        amounts = dict(before=99, boundary=100, after=101, multi=1000)
        snapshot = dict(pools=[pool])
        no_allocation = dict(status=400, body=dict(error='NO_EXECUTABLE_ALLOCATION'))
        no_route = dict(status=404, body=dict(error='NO_ROUTE'))

        def reject(url, token, request):
            return no_allocation if request['kind'] == 'EXACT_IN' else no_route

        with patch.object(follow, 'scenarios', return_value=amounts), \
                patch.object(follow, 'read_http', side_effect=reject) as read:
            rejected = follow.check_uncovered(snapshot, 'router', 'token')
            self.assertEqual({r['scenario'] for r in rejected}, {'after', 'multi'})
            self.assertEqual(len(rejected), 8)
            read.side_effect = None
            for reply in (no_route, no_allocation, dict(status=200, body=dict(refund='1')),
                          dict(status=400, body=dict(error='NO_EXECUTABLE_ALLOCATION', refund='1'))):
                read.return_value = reply
                with self.subTest(reply=reply), self.assertRaisesRegex(ValueError, 'BASE_WORD_TRUNCATED_QUOTE'):
                    follow.check_uncovered(snapshot, 'router', 'token')

    def setUp(self):
        # Prices and cumulative ticks at 67579267 immediately before the first Swap.
        self.core = dict(tick=-203537, liquidity='82521712175360379', sqrt_price_x96='3015517305518848076321589',
                         ticks=[dict(tick=-203600), dict(tick=-203500)])
        oracle = [dict(block_timestamp=i, initialized=True, tick_cumulative='0') for i in range(238)]
        oracle.extend([dict(block_timestamp=1796705749, tick_cumulative='-16219247916729', initialized=True),
                       dict(block_timestamp=1796706222, tick_cumulative='-16219344199475', initialized=True)])
        params = dict(seconds_ago=480, scaling_factor=7750000, base_fee=100, fee_cap=2000, initial_fee_enabled=False)
        self.state = dict(core=self.core, timestamp=1796706229, observations=oracle,
                          observation_index=239, observation_cardinality=240, view_origin=follow.CALLER,
                          voter_gauge_alive=False, view_unstaked_fee=0, view_swap_fee=255,
                          swap_fee_module=dict(kind='dynamic', dynamic=params),
                          origins=[dict(origin=follow.CALLER, view_swap_fee=255, view_unstaked_fee=0, discount=0)])

    def test_negative_tick_and_swap_before_second_anchor(self):
        fee = follow._fee(self.state)
        self.assertEqual(fee, 255)
        curve = dict(v3=self.core, fee_numerator=fee, fee_denominator=10**6)
        amount = 6613773934524880
        paid, delivered, cost = follow.v3_step(curve, True, amount, exact_in=True)
        self.assertEqual((paid, delivered), (amount, 9578593))
        self.assertEqual(cost, follow.ceil(amount * fee, 10**6))
        with self.assertRaisesRegex(ValueError, 'V3 tick crossing'):
            follow.v3_step(curve, True, 10**20, exact_in=True)
        with self.assertRaisesRegex(ValueError, 'V3 tick crossing'):
            follow.v3_step(curve, False, 10**20)

    def test_fee_rejects_stale_view_or_origin(self):
        self.state['observations'][-2]['tick_cumulative'] = '-16219247917209'
        with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_FEE'):
            follow._fee(self.state)
        self.state['origins'][0]['origin'] = follow.RECIPIENT
        with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_ORIGIN'):
            follow._fee(self.state)

    def test_stale_quote_rejected_in_both_directions(self):
        snapshot = dict(pools=[dict(token0='A', token1='B')])
        unavailable = dict(status=503, body=dict(error='CHAIN_NOT_READY'))
        with patch.object(follow, 'read_http', return_value=unavailable):
            results = follow.check_unavailable(snapshot, 'router', 'token')
        self.assertEqual({(r['request']['kind'], r['request']['sellToken']) for r in results},
                         {(kind, sell) for kind in ('EXACT_IN', 'EXACT_OUT') for sell in ('A', 'B')})
        with patch.object(follow, 'read_http', side_effect=[unavailable] * 3 + [dict(status=200)]):
            with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_STALE_QUOTE'):
                follow.check_unavailable(snapshot, 'router', 'token')

    def test_crossing_grid_and_outage_use_the_same_amounts(self):
        pool = dict(token0='A', token1='B', slipstream_context=self.state)
        amounts = dict(before=99, boundary=100, after=101, multi=1000)
        unavailable = dict(status=503, body=dict(error='CHAIN_NOT_READY'))
        with patch.object(follow, 'scenarios', return_value=amounts), \
                patch.object(follow, 'read_http', return_value=unavailable):
            rows = list(follow._requests(pool, 255))
            rejected = follow.check_unavailable(dict(pools=[pool]), 'router', 'token', cross_ticks=True)
        self.assertEqual(len(rows), 16)
        self.assertEqual([r['request'] for r in rejected], [req for _, _, req in rows])
        self.assertEqual({(req['kind'], req['sellToken'], name) for name, _, req in rows},
                         {(kind, sell, name) for kind in ('EXACT_IN', 'EXACT_OUT')
                          for sell in ('A', 'B') for name in amounts})
        for name, endpoint, req in rows:
            exact_in = req['kind'] == 'EXACT_IN'
            self.assertEqual(endpoint, '/v1/quote' if exact_in else '/v1/quote-exact-out')
            self.assertEqual(req['sellAmount' if exact_in else 'buyAmount'], str(amounts[name]))
            if not exact_in:
                self.assertEqual(req['maxSellAmount'], str(10**24))

    def test_crossing_grid_rejects_duplicate_amounts_or_missing_boundary(self):
        for amounts in (dict(before=1, boundary=2, after=2, multi=4), dict(before=1, after=3, multi=4)):
            with patch.object(follow, 'scenarios', return_value=amounts), \
                    self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_SCENARIOS'):
                list(follow._requests(dict(token0='A', token1='B'), 255))
