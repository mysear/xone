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
    def test_uninitialized_word_endpoint(self):
        steps = [dict(crossed=False, reached=True, target_tick=-179300, sqrt_after=30),
                 dict(crossed=False, reached=False, target_tick=-179200, sqrt_after=30)]
        self.assertEqual(q.tick_after(dict(sqrt_after=30, steps=steps), False), -179300)
        self.assertEqual(q.tick_after(dict(sqrt_after=30, steps=steps), True), -179301)

    def test_negative_bitmap_positions_and_boundary_tick(self):
        core = dict(tick=-203537, tick_spacing=100, ticks=[dict(tick=t) for t in (-203600, -203500)])
        self.assertEqual(q.quoter_count(core, -203537), 1)
        self.assertEqual(q.quoter_count(core, -203600), 1)
        self.assertEqual(q.quoter_count(core, -203601), 2)
        self.assertEqual(q.quoter_count(core, -203500), 1)
        steps = [dict(crossed=True, target_tick=-203600, sqrt_after=10),
                 dict(crossed=False, target_tick=-203700, sqrt_after=10)]
        self.assertEqual(q.tick_after(dict(sqrt_after=10, steps=steps), True), -203601)

    def test_crossing_calls_and_replay(self):
        self.report['case'] = 'base-active-static-cross-ticks'
        amounts = dict(before=10, boundary=11, after=12, multi=25)
        def compute(pool, fee, zero, exact_in, amount):
            return dict(paid=amount, delivered=amount, fee_amount=1, sqrt_after=20,
                        steps=[dict(crossed=True, sqrt_after=20, target_tick=-203600 if zero else -203500)])

        def crossing_reply(url, request, method):
            data = request['params'][0]['data']
            if data[:10] not in q.SELECTORS.values():
                return reply(url, request, method)
            value = int(data[138:202], 16)
            count = 2 if data[10:74] == q.word(q.ACTIVE_WETH) else 1
            return dict(jsonrpc='2.0', id=request['id'], result=f'0x{value:064x}{20:064x}{count:064x}{1:064x}')

        with patch.object(q, '_fee', return_value=255), patch.object(q, 'compute', side_effect=compute), \
                patch('base_active_quotes.scenarios', return_value=amounts), \
                patch.object(q, 'capture_rpc_reply', side_effect=crossing_reply) as fetch:
            for view in self.report['views']:
                pool, = view['pools']
                pool['slipstream_context']['core'].update(
                    tick=-203537, ticks=[dict(tick=t) for t in (-203600, -203500)])
                old, view['rows'] = view['rows'], []
                for name, _, req in q._requests(pool, 255):
                    v = deepcopy(next(r for r in old if r['request']['kind'] == req['kind'] and
                                      r['request']['sellToken'] == req['sellToken']))
                    amount = str(amounts[name])
                    v['quote'].update(quoteId=v['quote']['quoteId'] + name, consumedIn=amount,
                                      grossBuyAmount=amount, requiredSellAmount=amount, buyAmount=amount)
                    result = compute(pool, 255, req['sellToken'] == q.ACTIVE_WETH, True, int(amount))
                    v.update(request=req, scenario=name, tick_math=result,
                             swap_fee=255, fee_amount='1')
                    view['rows'].append(v)
            archive = q.compare(self.report, 'hash', q.DEFAULT_RPC)
            q.compare(self.report, 'hash', q.DEFAULT_RPC, archive)
            self.assertEqual(fetch.call_count, 108)
            for pos in (0, 1, 2):
                bad = deepcopy(archive)
                response = bad['rows'][2]['response']
                offset = 2 + pos * 64
                response['result'] = response['result'][:offset] + '0'*64 + response['result'][offset+64:]
                with self.assertRaisesRegex(ValueError, 'QUOTER_MISMATCH'):
                    q.compare(self.report, 'hash', q.DEFAULT_RPC, bad)
            for mutate in (lambda rows: rows.pop(), lambda rows: rows.reverse(),
                           lambda rows: rows[0]['request'].update(sellAmount='99'),
                           lambda rows: rows[1]['tick_math'].update(sqrt_after=1)):
                changed = deepcopy(self.report)
                mutate(changed['views'][-1]['rows'])
                with self.assertRaises(ValueError):
                    q.compare(changed, 'hash', q.DEFAULT_RPC, archive)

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
