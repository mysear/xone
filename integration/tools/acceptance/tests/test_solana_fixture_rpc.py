from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import orca_smoke as orca
import rayclmm_smoke as clmm
import raydium_smoke as cpmm
from solana_fixture_rpc import check_single_pool_route


OPTIONS = {'commitment': 'finalized', 'encoding': 'base64'}
MODULES = {cpmm: 'raydium_cpmm', clmm: 'raydium_clmm', orca: 'orca_whirlpool'}


def requested_keys(module):
    if module is clmm:
        return sorted(module.BASE['rpc_request_accounts'])
    state = module.BASE['pool'][MODULES[module]]
    keys = set(module.BASE['pool_config']['accounts'])
    keys.update([module.PROGRAM, module.TOKEN, module.CLOCK, state['programdata']])
    if module is orca:
        keys.add(state['oracle'])
        keys.update(a['address'] for a in state['tick_arrays'])
    return sorted(keys)


class SolanaFixtureRPCTest(unittest.TestCase):
    def test_exact_in_uses_allocated_route_and_nested_path_quote(self):
        for module in MODULES:
            pool = module.Chain().pool()
            for forward in (True, False):
                sell, buy = (pool['token0'], pool['token1']) if forward else (pool['token1'], pool['token0'])
                edge = dict(pool_id=pool['pool_id'], protocol=pool['protocol'], zero_for_one=forward, to=buy)
                path = dict(tokens=[sell, buy], edges=[edge], amount_in='200', amount_out='197')
                route = dict(path=path, amount_in='200', amount_out='197')
                quote = dict(kind='EXACT_IN', routes=[route])

                def check():
                    check_single_pool_route('router', quote, pool, forward, '200', '197', exact_in=True)

                check()
                for obj, key, bad in (
                    (quote, 'kind', 'EXACT_OUT'), (quote, 'routes', [path]),
                    (route, 'amount_in', '201'), (route, 'amount_out', '196'),
                    (path, 'amount_in', '201'), (path, 'amount_out', '196'),
                    (path, 'tokens', [buy, sell]), (path, 'edges', [edge, edge]),
                    (edge, 'zero_for_one', not forward), (edge, 'pool_id', 'wrong'),
                    (edge, 'protocol', 'wrong'), (edge, 'to', sell),
                ):
                    with self.subTest(module=module.__name__, forward=forward, key=key):
                        original = obj[key]
                        obj[key] = bad
                        with self.assertRaises(RuntimeError):
                            check()
                        obj[key] = original

    def test_only_successful_finalized_blocks_count_toward_finalized_report(self):
        chain = cpmm.Chain()
        slot = chain.head
        chain.rpc('getBlock', [slot, {'commitment': 'confirmed'}])
        self.assertEqual((chain.block_reads, chain.confirmed_block_reads), (0, 1))
        chain.advance()
        for commitment in ('finalized', 'confirmed', 'confirmed'):
            chain.rpc('getBlock', [slot, {'commitment': commitment}])
        with self.assertRaises(ValueError):
            chain.rpc('getBlock', [slot + 2, {'commitment': 'finalized'}])
        self.assertEqual((chain.block_reads, chain.confirmed_block_reads), (1, 3))

    def test_finalized_accounts_obey_floor_and_preserve_request_order(self):
        for module, count in ((cpmm, 10), (clmm, 18), (orca, 14)):
            with self.subTest(module=module.__name__):
                chain = module.Chain()
                keys = requested_keys(module)
                self.assertEqual(len(keys), count)
                accounts = chain.accounts()
                for extra in ({}, {'minContextSlot': 0}, {'minContextSlot': chain.head - 1},
                              {'minContextSlot': chain.head}):
                    keys.reverse()
                    result = chain.rpc('getMultipleAccounts', [keys, dict(OPTIONS, **extra)])
                    self.assertEqual(result, {'context': {'slot': chain.head},
                                              'value': [accounts[k] for k in keys]})

    def test_rejected_requests_cannot_count_as_fault_reads(self):
        for module in MODULES:
            chain = module.Chain()
            chain.advance('clock-slot')
            keys = requested_keys(module)
            invalid = [[keys, dict(OPTIONS, minContextSlot=floor)] for floor in
                       (chain.head + 1, -1, False, True, None, 1.5, '1')]
            invalid.extend([[keys, dict(OPTIONS, commitment='confirmed')],
                            [keys, dict(OPTIONS, encoding='jsonParsed')], [keys], [keys, None]])
            invalid.extend([bad, OPTIONS] for bad in (
                keys[1:], keys + keys[:1], keys[1:] + keys[1:2], keys[1:] + ['other'], keys[1:] + [[]]))
            for params in invalid:
                with self.subTest(module=module.__name__, params=params), self.assertRaises(ValueError):
                    chain.rpc('getMultipleAccounts', params)
            self.assertEqual(chain.reads, 0)
            with self.assertRaises(ValueError):
                chain.require_fault_read()
            chain.advance('unchanged-fault')
            with self.assertRaises(ValueError):
                chain.rpc('getMultipleAccounts', [keys, OPTIONS])
            with self.assertRaises(ValueError):
                chain.require_fault_read()

    def test_confirmed_head_and_immutable_history(self):
        confirmed = {'commitment': 'confirmed'}
        finalized = {'commitment': 'finalized'}
        for module in MODULES:
            with self.subTest(module=module.__name__):
                chain = module.Chain()
                slot = chain.head
                first = chain.rpc('getBlock', [slot, confirmed])
                chain.advance(timestamp=chain.timestamp + 1)
                self.assertEqual(chain.rpc('getSlot', [confirmed]), slot + 1)
                current = chain.rpc('getBlock', [slot + 1, finalized])
                self.assertEqual(current['previousBlockhash'], first['blockhash'])
                self.assertEqual(current['parentSlot'], slot)
                self.assertEqual(current['blockTime'], first['blockTime'] + 1)
                chain.advance(timestamp=chain.timestamp + 1)
                self.assertEqual(chain.rpc('getBlock', [slot, finalized]), first)
                self.assertEqual(chain.rpc('getBlock', [slot + 1, confirmed]), current)
                for bad in (slot - 1, chain.head + 1, float(slot), str(slot), None):
                    with self.assertRaises(ValueError):
                        chain.rpc('getBlock', [bad, finalized])
                for method, params in [('getBlock', [slot, {'commitment': 'processed'}]),
                                       ('getSlot', []), ('getAccountInfo', [slot, finalized])]:
                    with self.assertRaises(ValueError):
                        chain.rpc(method, params)

    def test_fault_changes_requested_account_and_next_slot_recovers(self):
        common = ['program-code', 'program-slot', 'token-code', 'clock-slot', 'vault-authority']
        for module, changes, faults in (
            (cpmm, {}, ['pool-pause', 'not-open', 'creator-mode', 'creator-ledger', 'padding', 'missing-account']),
            (clmm, {'fees_changed': True}, ['pool-pause', 'fee-on-output', 'custom-seed', 'dynamic-fee',
                'not-open', 'reward', 'limit-order', 'tick-net', 'missing-array', 'observation-index']),
            (orca, {'layout': 'dynamic'}, ['null-oracle', 'adaptive-tier', 'oracle', 'reward',
                'future-reward-time', 'config-flags', 'tick-net', 'missing-array']),
        ):
            keys = requested_keys(module)
            chain, clean = module.Chain(), module.Chain()
            state = chain.pool()[MODULES[module]]
            for fault in common + faults:
                with self.subTest(module=module.__name__, fault=fault):
                    chain.advance(fault, **changes)
                    clean.advance(timestamp=chain.timestamp, **changes)
                    with self.assertRaises(ValueError):
                        chain.require_fault_read()
                    result = chain.rpc('getMultipleAccounts', [keys, OPTIONS])
                    chain.require_fault_read()
                    actual = dict(zip(keys, result['value']))
                    expected = clean.accounts()
                    changed = {key for key in keys if actual[key] != expected[key]}
                    self.assertTrue(changed)
                    if fault in ('missing-account', 'missing-array', 'null-oracle'):
                        if fault == 'missing-account':
                            missing = state['vault0']
                        elif fault == 'missing-array':
                            missing = state['tick_arrays'][0]['address']
                        else:
                            missing = state['oracle']
                        self.assertEqual(changed, {missing})
                        self.assertIsNone(actual[missing])
                    elif fault in ('limit-order', 'tick-net'):
                        self.assertLessEqual(changed, {a['address'] for a in state['tick_arrays']})
                    else:
                        target = {
                            'clock-slot': module.CLOCK, 'token-code': module.TOKEN,
                            'program-code': state['programdata'], 'program-slot': state['programdata'],
                            'vault-authority': state['vault0'], 'oracle': state.get('oracle'),
                            'config-flags': state.get('whirlpools_config'),
                            'observation-index': state.get('observation'),
                        }.get(fault, chain.pool()['pool_id'])
                        self.assertEqual(changed, {target})
                    chain.advance()
                    clean.advance()
                    with self.assertRaises(ValueError):
                        chain.require_fault_read()
                    restored = chain.rpc('getMultipleAccounts', [keys, OPTIONS])
                    self.assertEqual(restored['context']['slot'], result['context']['slot'] + 1)
                    self.assertEqual(restored, clean.rpc('getMultipleAccounts', [keys, OPTIONS]))
