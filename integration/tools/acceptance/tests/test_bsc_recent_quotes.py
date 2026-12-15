from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bsc_recent_quotes as quotes


class RecentQuotes(unittest.TestCase):
    def setUp(self):
        self.block = dict(chain_key='evm:56', number_or_slot=101, hash='0x' + 'ab' * 32,
                          parent_hash='0x' + 'cd' * 32, timestamp_ms=9000)
        self.swap = dict(bank_block_number=101, bank_block_hash=self.block['hash'], bank_unix_timestamp=9,
                         unlocked=True, price0_cumulative_last='8', price1_cumulative_last='12', block_timestamp_last=7,
                         factory_code_sha256=quotes.CASE.factory['factory_code_sha256'])
        self.pool = dict(chain_key='evm:56', pool_id=quotes.PAIR['id'],
                         v2=dict(factory=quotes.CASE.factory['address'], code_sha256=quotes.CASE.factory['pool_code_sha256'],
                                 swap=self.swap))
        for key in ('token0', 'token1', 'protocol', 'fee_numerator', 'fee_denominator'):
            self.pool[key] = quotes.PAIR[key]
        self.reserves(10**24, 10**21)

    def reserves(self, x, y):
        self.pool.update(reserve0=str(x), reserve1=str(y))
        self.swap.update(raw_balance0=str(x), raw_balance1=str(y))

    def test_four_router_requests_and_rounding(self):
        rows = [quotes._fill(self.pool, r) for _, r in quotes._requests()]
        self.assertEqual(len(rows), 4)
        self.assertEqual(rows[0], (10**18, 9975 * 10**21 // (10000 * 10**6 + 9975)))
        self.assertEqual(rows[3], (10**21 * 10000 // (999999 * 9975) + 1, 10**18))
        self.reserves(9975, 2)
        request = dict(list(quotes._requests())[1][1], buyAmount='1')
        self.assertEqual(quotes._fill(self.pool, request), (10001, 1))
        self.swap['raw_balance0'] = '9974'
        with self.assertRaisesRegex(ValueError, 'BALANCES'):
            quotes._fill(self.pool, request)

    def test_reject_different_anchor_or_fee(self):
        snapshot = dict(pools=[self.pool], reference=dict(block=self.block))
        self.assertIs(quotes._pool(snapshot), self.pool)
        for item, key, changed in ((self.swap, 'bank_block_number', 102), (self.pool, 'fee_numerator', 30),
                                   (self.swap, 'unlocked', False)):
            original = item[key]
            item[key] = changed
            with self.assertRaisesRegex(ValueError, 'BSC_RECENT_POOL'):
                quotes._pool(snapshot)
            item[key] = original

    def test_retry_only_unrecorded_online_http_429(self):
        url = quotes.SOURCES[1]
        witness = quotes.WitnessRPC(url, 17)
        error = ValueError('curl: (22) The requested URL returned error: 429')
        raw = b'{"jsonrpc":"2.0","id":1,"result":"0x38"}'
        with patch('parser_pool_witness.rpc_wire', side_effect=[error, raw]), patch.object(quotes.time, 'sleep') as sleep:
            self.assertEqual(quotes._read(witness, 'eth_chainId', []), '0x38')
            sleep.assert_called_once_with(1)
        self.assertEqual(len(witness.records), 1)
        with patch('parser_pool_witness.rpc_wire', side_effect=error) as wire, patch.object(quotes.time, 'sleep') as sleep:
            with self.assertRaisesRegex(ValueError, 'alchemy.com/public:eth_chainId:2'):
                quotes._read(witness, 'eth_chainId', [])
            self.assertEqual(wire.call_count, 4)
            self.assertEqual([c.args[0] for c in sleep.call_args_list], [1, 2, 4])
        replay = quotes.WitnessRPC(url, 17, witness.records)
        with patch.object(replay, 'exchange', side_effect=error), patch.object(quotes.time, 'sleep') as sleep:
            with self.assertRaisesRegex(ValueError, 'BSC_RECENT_RPC'):
                quotes._read(replay, 'eth_chainId', [])
            sleep.assert_not_called()

    def test_offline_source_recomputes_expected_amount_and_anchor(self):
        header = dict(number='0x65', timestamp='0x9', hash=self.block['hash'], parentHash=self.block['parent_hash'])
        answers = iter(['0x38', header] + ['0x' + result for _, _, result in quotes._calls(self.pool)])

        def wire(*_):
            return quotes.canonical(dict(jsonrpc='2.0', id=1, result=next(answers))).encode()

        url = quotes.SOURCES[0]
        with patch('parser_pool_witness.rpc_wire', side_effect=wire):
            records = quotes._source(url, self.block, self.pool, None)
        self.assertEqual(len(records), 17)
        self.assertEqual(quotes._source(url, self.block, self.pool, records), records)
        final = records[-1]
        final['response'] = quotes.canonical(dict(jsonrpc='2.0', id=1, result='0x' + '0' * 256))
        final['response_sha256'] = quotes.digest(final['response'].encode())
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_CALL'):
            quotes._source(url, self.block, self.pool, records)
        records[2]['request']['params'][1]['requireCanonical'] = False
        with self.assertRaisesRegex(RuntimeError, 'WITNESS_REQUEST'):
            quotes._source(url, self.block, self.pool, records)
