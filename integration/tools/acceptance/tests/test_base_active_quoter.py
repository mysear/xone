from copy import deepcopy
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import base_active_quoter as q


def fixture():
    views = []
    for index in range(4):
        slot = min(index, 2)
        block = dict(chain_key='evm:8453', number_or_slot=q.ACTIVE_HEIGHT + slot,
                     hash=q.ACTIVE.current_hashes[slot])
        ref = dict(block=block, journal_seq=index + 1, online_generation=1 + int(index == 3))
        state = dict(block_hash=block['hash'], block_number=block['number_or_slot'],
                     core=dict(factory=q.SLIPSTREAM_FACTORY, tick_spacing=100))
        pool = dict(pool_id=q.ACTIVE_NEW_POOL, protocol=q.SLIPSTREAM_PROTOCOL, token0=q.ACTIVE_WETH,
                    token1=q.ACTIVE_USDC, slipstream_context=state)
        rows = []
        for sell, buy in [(q.ACTIVE_USDC, q.ACTIVE_WETH), (q.ACTIVE_WETH, q.ACTIVE_USDC)]:
            path = dict(tokens=[sell, buy], edges=[dict(pool_id=q.ACTIVE_NEW_POOL,
                        protocol=q.SLIPSTREAM_PROTOCOL, zero_for_one=sell == q.ACTIVE_WETH)])
            for kind in ('EXACT_IN', 'EXACT_OUT'):
                common = dict(kind=kind, chainKey=block['chain_key'])
                request = dict(common, caller=q.SLIPSTREAM_ORIGIN, sellToken=sell, buyToken=buy)
                quote = dict(common, quoteId=f'{index}-{len(rows)}', snapshotRef=ref, quoteViewId=str(index),
                             executionBinding=dict(caller=q.SLIPSTREAM_ORIGIN), consumedIn='15', grossBuyAmount='12')
                if kind == 'EXACT_IN':
                    request.update(sellAmount='15')
                    quote.update(routes=[dict(path=path)])
                else:
                    request.update(buyAmount='12')
                    quote.update(routes=[path], requiredSellAmount='15', buyAmount='12')
                rows.append(dict(request=request, quote=quote))
        views.append(dict(view=str(index), reference=ref, rows=rows, pools=[pool]))
    return dict(views=views)


def reply(url, request, method):
    calldata = request['params'][0]['data']
    if calldata == '0xc45a0155':
        result = q.word(q.SLIPSTREAM_FACTORY)
    elif calldata.startswith('0x28af8d0b'):
        result = q.word(q.ACTIVE_NEW_POOL)
    else:
        amount = {'0x9e7defe6': 12, '0xfa6af908': 15}[calldata[:10]]
        result = f'{amount:064x}' + '0' * 192
    return dict(id=request['id'], jsonrpc='2.0', result='0x' + result)


class BaseActiveQuoterTest(unittest.TestCase):
    def setUp(self):
        self.report = fixture()
        with patch.object(q, 'capture_rpc_reply', side_effect=reply):
            self.archive = q.compare(self.report, 'hash', q.DEFAULT_RPC)

    def test_matches_all_views_and_excludes_duplicate_operators(self):
        self.assertEqual(48, len(self.archive['rows']))
        self.assertEqual([], self.archive['parser_operator_overlap'])
        with patch.object(q, 'capture_rpc_reply', side_effect=AssertionError):
            q.compare(self.report, 'hash', q.DEFAULT_RPC, self.archive)
        with self.assertRaisesRegex(ValueError, 'QUOTER_SOURCES'):
            q.compare(self.report, 'hash', [q.DEFAULT_RPC[0]] * 2, self.archive)
        with self.assertRaisesRegex(ValueError, 'QUOTER_ARCHIVE'):
            q.compare(self.report, 'hash', q.DEFAULT_RPC[::-1], self.archive)

    def test_reject_changed_receipt_or_request(self):
        for mutate in (lambda rows: rows.pop(),
                       lambda rows: rows[0]['response'].update(result='0x' + '0' * 64),
                       lambda rows: rows[1]['response'].update(result='0x' + '0' * 64),
                       lambda rows: rows[2]['request']['params'][0].update({'from': q.ACTIVE_USDC}),
                       lambda rows: rows[2]['request']['params'][1].update(requireCanonical=1),
                       lambda rows: rows[2]['request']['params'][1].update(blockHash=q.ACTIVE.current_hashes[2]),
                       lambda rows: rows[-1]['response'].update(result='0x' + '0' * 256)):
            archive = deepcopy(self.archive)
            mutate(archive['rows'])
            with self.assertRaises(ValueError):
                q.compare(self.report, 'hash', q.DEFAULT_RPC, archive)

    def test_reject_changed_quotes_even_with_same_report_label(self):
        for mutate in (lambda v: v['rows'].pop(),
                       lambda v: v['reference'].update(online_generation=1),
                       lambda v: v['rows'][0]['quote'].update(grossBuyAmount='13'),
                       lambda v: v['rows'][1]['quote'].update(requiredSellAmount='14', consumedIn='14')):
            report = deepcopy(self.report)
            mutate(report['views'][-1])
            with self.assertRaises(ValueError):
                q.compare(report, 'hash', q.DEFAULT_RPC, self.archive)
