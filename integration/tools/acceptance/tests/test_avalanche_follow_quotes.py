from copy import deepcopy
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import avalanche_follow_quotes as follow


class AvalancheQuoteTest(unittest.TestCase):
    def setUp(self):
        self.ref = dict(block=dict(chain_key='evm:43114'), scope_hash='scope', journal_seq=51)
        self.v3 = dict(pool_id='pool', protocol='uniswap-v3', token0='A', token1='B')
        self.lfj = dict(pool_id='bin', protocol='lfj-lb-v21', token0='C', token1='B', lfj=dict(bins=[]))
        self.snapshot = dict(reference=self.ref, pools=[self.v3, self.lfj])
        self.path = [(self.v3, True)]
        (_, self.request), _ = follow._requests(self.path, 100, 50)
        path = dict(tokens=['A', 'B'], edges=[dict(pool_id='pool', protocol='uniswap-v3',
                                                  zero_for_one=True, to='B')], amount_in='100', amount_out='90')
        self.quote = dict(snapshotRef=deepcopy(self.ref), scopeHash='scope', chainKey='evm:43114', kind='EXACT_IN',
                          quoteId='q', planHash='p', requestHash='r', quoteViewId='view', executionBindingHash='b',
                          executionBinding=dict(caller=self.request['caller'], recipient=self.request['recipient'],
                                                requestHash='r', quoteViewId='view'),
                          routes=[dict(path=path, amount_in='100', amount_out='90')], consumedIn='100',
                          grossBuyAmount='90', refund='0', sellAmount='100', minBuyAmount='89')

    def test_single_pool_ref_amount_and_direction(self):
        with patch.object(follow, '_fills', return_value=[(100, 90)]):
            follow._verify(self.ref, self.path, self.request, self.quote)
            self.quote['snapshotRef']['journal_seq'] += 1
            with self.assertRaisesRegex(ValueError, 'FOLLOW_BINDING'):
                follow._verify(self.ref, self.path, self.request, self.quote)
            self.quote['snapshotRef'] = self.ref
            self.quote['routes'][0]['path']['edges'][0]['zero_for_one'] = False
            with self.assertRaisesRegex(ValueError, 'FOLLOW_ROUTE_AMOUNTS'):
                follow._verify(self.ref, self.path, self.request, self.quote)

    def test_exact_out_intermediate_delivery_and_surplus(self):
        path = [(self.lfj, True), (self.v3, False)]
        _, (_, request) = follow._requests(path, 100, 50)
        route = dict(tokens=['C', 'B', 'A'], edges=[
            dict(pool_id='bin', protocol='lfj-lb-v21', zero_for_one=True, to='B'),
            dict(pool_id='pool', protocol='uniswap-v3', zero_for_one=False, to='A')],
            amount_in='100', amount_out='50', amounts=['100', '90', '50'], intermediate_surplus={'B': '2'})
        units = dict(inputUnit='token-atom', outputUnit='token-atom')
        trace = [dict(routeIndex=0, targetOutput='50', outputSurplus='0', hops=[
            dict(poolId='bin', tokenIn='C', tokenOut='B', amountIn='100', amountDelivered='92',
                 nextHopInput='90', intermediateSurplus='2', **units),
            dict(poolId='pool', tokenIn='B', tokenOut='A', amountIn='90', amountDelivered='50', **units)])]
        quote = dict(self.quote, kind='EXACT_OUT', grossBuyAmount='50', routes=[route], requiredSellAmount='100',
                     maxSellAmount='100', buyAmount='50', minBuyAmount='50', inputBudget='1000000000',
                     unusedInputBudget='999999900', outputSurplus='0', intermediateSurplus={'B': '2'},
                     routeSettlements=trace, routeSettlementHash=follow.canonical(
                         ['exact-out-route-settlement/v1', 'p', trace]))
        with patch.dict(follow.MATH, {'uniswap-v3': lambda p, z, n, exact_in: (90, n),
                                      'lfj-lb-v21': lambda p, z, n, exact_in: (100, n + 2)}):
            follow._verify(self.ref, path, request, quote)
            trace[0]['hops'][0]['amountDelivered'] = '90'
            quote['routeSettlementHash'] = follow.canonical(['exact-out-route-settlement/v1', 'p', trace])
            with self.assertRaisesRegex(ValueError, 'FOLLOW_SETTLEMENT'):
                follow._verify(self.ref, path, request, quote)
            quote['grossBuyAmount'] = '51'
            with self.assertRaisesRegex(ValueError, 'FOLLOW_ROUTE_AMOUNTS'):
                follow._verify(self.ref, path, request, quote)

    def test_empty_bin_and_stopped_owner_are_distinct(self):
        no_route = dict(status=404, body=dict(error='NO_ROUTE'))
        unavailable = dict(status=503, body=dict(error='CHAIN_NOT_READY'))
        with patch.object(follow, 'read_http', return_value=unavailable):
            rejected = follow.check_unavailable(self.snapshot, 'router', 'token')
            self.assertEqual(len({(r['request']['kind'], r['request']['sellToken']) for r in rejected}), 4)
        with patch.object(follow, 'read_http', return_value=no_route):
            with self.assertRaisesRegex(ValueError, 'FOLLOW_EXPECTED_CHAIN_NOT_READY'):
                follow.check_unavailable(self.snapshot, 'router', 'token')
        ok = dict(status=200, body=self.quote)
        with patch.object(follow, '_verify', return_value=dict(quote=self.quote)):
            with patch.object(follow, 'read_http', side_effect=[ok]*4 + [no_route]*4):
                checked = follow.check_snapshot(self.snapshot, 'router', 'token')
                self.assertFalse(checked['funded'])
                self.assertEqual((len(checked['rows']), len(checked['rejected'])), (4, 4))
            with patch.object(follow, 'read_http', return_value=ok):
                with self.assertRaisesRegex(ValueError, 'FOLLOW_EXPECTED_NO_ROUTE'):
                    follow.check_snapshot(self.snapshot, 'router', 'token')
