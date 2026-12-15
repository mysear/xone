from pathlib import Path
import sys
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import live_bank_quote_parity as live


def fixture():
    pools = {}
    for protocol, a, b in [(live.CPMM, 'A', 'B'), (live.ORCA, 'B', 'C'), (live.CLMM, 'D', 'E')]:
        pools[protocol] = dict(pool_id=protocol, protocol=protocol, token0=a, token1=b,
                               token_behavior='standard', adapter_version=live.ENGINES[protocol][3],
                               chain_key=live.CHAIN)
    return pools


def request(kind, sell, buy, hops):
    req = dict(chainKey=live.CHAIN, kind=kind, sellToken=sell, buyToken=buy, slippageBps=50,
               constraints=dict(maxHops=hops), verification='FAST')
    if kind == 'EXACT_IN':
        req['sellAmount'] = '1000'
    else:
        req.update(buyAmount='17' if sell in 'DE' else '100', maxSellAmount='1000')
    return req


class LiveBankTests(unittest.TestCase):
    def test_serial_quotes_may_reuse_a_head_but_never_go_back(self):
        def evaluate(replayed):
            def responses(sequences):
                return dict(rows=[dict(snapshot_ref=dict(journal_seq=n)) for n in sequences])

            stages = [responses([1] * 16), responses(replayed), dict(withdrawn=16),
                      responses(list(range(20, 36)))]
            with patch.object(live, 'Oracle'), \
                    patch.object(live, 'read', return_value=([dict(owner_snapshot={})], 'digest')), \
                    patch.object(live, 'pools_by_protocol', return_value=fixture()), \
                    patch.object(live, 'stage', side_effect=stages):
                return live.evaluate(Path('.'))

        self.assertTrue(evaluate([2] * 8 + [3] * 8)['passed'])
        self.assertTrue(evaluate(list(range(2, 18)))['passed'])
        for sequences, message in [([2, 4, 3] + [5] * 13, 'regressed within serial quotes'),
                                   ([1] + [2] * 15, 'no journal advance after recovery')]:
            with self.subTest(sequences=sequences):
                result = evaluate(sequences)
                self.assertFalse(result['passed'])
                self.assertIn('replayed:', result['errors'][0])
                self.assertIn(message, result['errors'][0])

    def test_conflicting_full_records_at_same_sequence_are_rejected(self):
        expected = live.requests(fixture())
        for field in ('unused_pool', 'reference', 'graph'):
            with self.subTest(field=field), patch.object(live, 'compare', return_value={}) as compare:
                rows = [dict(request=request(kind, 'A', 'B', 1), response=dict(graphVersion=2),
                             owner_snapshot=dict(reference=dict(journal_seq=7, writer_epoch=1),
                                                 pools=list(fixture().values())))
                        for kind in ('EXACT_IN', 'EXACT_OUT')]
                if field == 'unused_pool':
                    rows[1]['owner_snapshot']['pools'][2]['reserve0'] = '1'
                elif field == 'reference':
                    rows[1]['owner_snapshot']['reference']['writer_epoch'] = 2
                else:
                    rows[1]['response']['graphVersion'] = 3
                with self.assertRaisesRegex(ValueError, 'conflicting owner snapshot'):
                    live.stage(rows * 8, expected, None)
                compare.assert_called_once()

    def test_withdrawal_requires_every_original_request_once(self):
        expected = live.requests(fixture())
        rows = [dict(request=request(kind, a, b, hops), http_status=503,
                     response=dict(chainKey=live.CHAIN, error='CHAIN_NOT_READY'))
                for path, hops in [('AB', 1), ('BC', 1), ('DE', 1), ('AC', 2)]
                for a, b in (path, path[::-1]) for kind in ('EXACT_IN', 'EXACT_OUT')]
        self.assertEqual(live.stage(rows, expected, None, True), dict(withdrawn=16))
        for invalid in [rows[:-1], rows[:-1] + [rows[0]]]:
            with self.assertRaises(ValueError):
                live.stage(invalid, expected, None, True)
        rows[0]['response']['routes'] = []
        with self.assertRaises(ValueError):
            live.stage(rows, expected, None, True)

    def test_exact_output_uses_native_intermediate_then_checks_reported_amounts(self):
        pools = fixture()
        ref = dict(block=dict(chain_key=live.CHAIN), journal_seq=1, owner_service='chain-parser-rust')
        req = request('EXACT_OUT', 'A', 'C', 2)
        spec = live.requests(pools)[live.canonical(req)]
        quote = dict(chainKey=live.CHAIN, verification=dict(success=False), estimateOnly=True,
                     kind=req['kind'], sellToken='A', buyToken='C', snapshotRef=ref,
                     quoteViewId=live.canonical(ref), graphVersion=1, protocolViewIds={},
                     routes=[dict(tokens=list('ABC'), edges=[])])
        for protocol in spec[0]:
            pool = pools[protocol]
            quote['routes'][0]['edges'].append(dict(pool_id=protocol, protocol=protocol,
                                                    zero_for_one=True, to=pool['token1']))
            key = protocol + '@' + pool['adapter_version']
            quote['protocolViewIds'][key] = live.protocol_view(pool, ref, 1)
        row = dict(http_status=200, request=req, response=quote, owner_snapshot=dict(reference=ref))
        oracle = Mock()
        oracle.quote.side_effect = [dict(amount_in='102', amount_out='100'),
                                    dict(amount_in='53', amount_out='102')]
        with patch.object(live, 'pools_by_protocol', return_value=pools), \
                patch.object(live, 'amounts', return_value=['53', '103', '100']):
            with self.assertRaisesRegex(ValueError, 'native amount mismatch'):
                live.compare(row, spec, oracle)
            self.assertEqual([c.args[2] for c in oracle.quote.call_args_list], [100, 102])
            pools[live.ORCA]['reserve0'] = '1'
            with self.assertRaisesRegex(ValueError, 'protocol state'):
                live.compare(row, spec, oracle)
            del pools[live.ORCA]['reserve0']
            quote['routes'][0]['edges'][0]['zero_for_one'] = False
            with self.assertRaisesRegex(ValueError, 'direction'):
                live.compare(row, spec, oracle)
            quote['snapshotRef'] = dict(ref, journal_seq=2)
            with self.assertRaisesRegex(ValueError, 'reference'):
                live.compare(row, spec, oracle)


if __name__ == '__main__':
    unittest.main()
