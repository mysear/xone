from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import shared_update_quality as quality


class QualityChecks(unittest.TestCase):
    def test_distinct_mode_requires_a_boolean(self):
        with self.assertRaisesRegex(ValueError, 'QUALITY_DISTINCT'):
            quality.audit_quality(dict(production_ready=False, waves=[{}], active={}, distinct_requests=1))

    def test_fixed_v3_matches_both_reference_legs_and_direction(self):
        state = dict(reference=dict(block=dict(number_or_slot=26511767), scope_hash=quality.digest(['pool'])))
        row = dict(chain='evm:1', archive_id='ethereum-uniswap-v3', family='Uniswap V3',
                   recipient=f'0x{0xbeef:040x}', pool_id='pool', report_sha256='a' * 64,
                   zero_for_one=False, amount_in='100000000000000', amount_out='165469',
                   reference_amount_in='100000000000000', reference_amount_out='165469',
                   delta_amount_in='0', delta_amount_out='0')
        quality._fixed_evm('evm:1', state, 0, row)
        for key, value in (('amount_in', '1'), ('reference_amount_out', '2'), ('delta_amount_in', '1'),
                           ('chain', 'evm:10'), ('zero_for_one', True), ('recipient', 'other'), ('pool_id', 'foreign')):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'FIXED'):
                quality._fixed_evm('evm:1', state, 0, dict(row, **{key: value}))

    def test_solana_native_integer_evidence_and_estimate_request(self):
        bank = quality._bank('cpmm')
        case, block, pool = bank
        state = dict(label=case, slot=block['number_or_slot'], view='v', graph_version=3,
                     reference=dict(block=block, scope_hash=quality.digest([pool['pool']]),
                                    adapter_set_hash=quality.digest(['version'])))
        request = quality.quote_grid_request(pool, False, True)
        row = dict(zero_for_one=False, kind='EXACT_OUT', graph_version=3, quote_view_id='v',
                   protocol_view_ids={'raydium-cpmm-creator@version': 'a' * 64},
                   sell_token=pool['mint_b'], buy_token=pool['mint_a'], amount_in='1059', amount_out='15000',
                   native_amount_in=1059, native_amount_out=15000,
                   estimate_request_hash=quality.estimate_request_hash(request))
        self.assertEqual(quality._solana(bank, state, row), (1059, 15000))
        distinct = dict(row, estimate_request_hash=quality.estimate_request_hash(dict(request, slippageBps=0)))
        self.assertEqual(quality._solana(bank, state, distinct, wave=0), (1059, 15000))
        with self.assertRaisesRegex(ValueError, 'SOLANA_REQUEST'):
            quality._solana(bank, state, distinct, wave=1)
        with self.assertRaisesRegex(ValueError, 'SOLANA_VIEW'):
            quality._solana(quality._bank('orca'), dict(state, label='orca'), row)
        with self.assertRaisesRegex(ValueError, 'SOLANA_VIEW'):
            ref = dict(state['reference'], block=dict(block, hash='wrong'))
            quality._solana(bank, dict(state, reference=ref), row)
        for mutation in (dict(native_amount_in=True, amount_in='1'), dict(amount_out='015000'),
                         dict(native_amount_out=1, amount_out='1'), dict(estimate_request_hash='foreign'),
                         dict(protocol_view_ids={'orca-whirlpools-rewards@version': 'a' * 64}),
                         dict(protocol_view_ids={'raydium-cpmm-creator@other': 'a' * 64}),
                         dict(native_amount_in=1000001, amount_in='1000001'), dict(zero_for_one=True)):
            with self.subTest(mutation=mutation), self.assertRaisesRegex(ValueError, 'SOLANA'):
                quality._solana(bank, state, dict(row, **mutation))

    def test_crossing_wave_uses_each_snapshots_independent_amount(self):
        refs = [dict(block=dict(chain_key='evm:56', number_or_slot=n)) for n in range(2)]
        pool = dict(token0='a', token1='b', pool_id='pool', protocol='pancake-v2')
        snapshots = [dict(reference=r, pools=[pool]) for r in refs]
        requests = [dict(sellToken=t, buyToken='b' if t == 'a' else 'a', kind='EXACT_IN',
                         sellAmount='200', slippageBps=0, chainKey='evm:56', caller='c', recipient='r')
                    for t in ('a', 'b')]
        rows = []
        for i, req in enumerate(requests):
            ref = dict(refs[i], scope_hash='scope')
            snapshots[i]['reference'] = ref
            gross = str(100 + i)
            path = dict(tokens=[req['sellToken'], req['buyToken']], edges=[dict(pool_id='pool',
                        protocol='pancake-v2', zero_for_one=i == 0, to=req['buyToken'])],
                        amount_in='200', amount_out=gross)
            quote_id = quality.digest(dict(request_hash='rq', plan_hash='ph', execution_binding_hash='bh', expires=2))
            quote = dict(kind='EXACT_IN', quoteId=quote_id, requestHash='rq', planHash='ph',
                         validity=dict(expiresAtMs=2), verification=dict(level='INDICATIVE', success=False),
                         snapshotRef=ref, quoteViewId=str(i), scopeHash='scope', chainKey='evm:56',
                         executionBindingHash='bh', executionBinding=dict(caller='c', recipient='r',
                         requestHash='rq', quoteViewId=str(i)), consumedIn='200', grossBuyAmount=gross,
                         sellAmount='200', minBuyAmount=gross, refund='0',
                         routes=[dict(path=path, amount_in='200', amount_out=gross)])
            rows.append(dict(kind='EXACT_IN', request=req, plan_hash='ph', request_hash='rq', quote_id=quote_id,
                             reference=ref, view=str(i), zero_for_one=i == 0, quote=quote))
        fills = [[(200, 100), (200, 98)], [(200, 99), (200, 101)]]
        with patch.object(quality, 'audit_search_policy'), patch.object(quality.active.pancake, '_binding',
                                                                       return_value='bh') as binding:
            quality._active_rows(rows, snapshots, ['0', '1'], requests, fills)
            self.assertEqual([c.args[2] for c in binding.call_args_list], snapshots)
            with self.assertRaisesRegex(ValueError, 'FOLLOW_ROUTE_AMOUNTS'):
                quality._active_rows(rows, snapshots, ['0', '1'], requests, [fills[0]] * 2)
            for row in rows:
                row['request'] = dict(row['request'], recipient=f'0x{0xbeef:040x}')
            with self.assertRaisesRegex(ValueError, 'FOLLOW_BINDING'):
                quality._active_rows(rows, snapshots, ['0', '1'], requests, fills, wave=0)
            for row in rows:
                row['quote']['executionBinding']['recipient'] = row['request']['recipient']
            quality._active_rows(rows, snapshots, ['0', '1'], requests, fills, wave=0)
            with self.assertRaisesRegex(ValueError, 'ACTIVE_VIEW'):
                quality._active_rows(rows, snapshots, ['0', '1'], requests, fills, wave=1)
            rows[1]['plan_hash'] = 'different'
            with self.assertRaisesRegex(ValueError, 'QUALITY_IDENTITY'):
                quality._active_rows(rows, snapshots, ['0', '1'], requests, fills, wave=0)
