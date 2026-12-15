from pathlib import Path
import json
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import orca_smoke
import raydium_smoke
import solana_fixture_exact_out as exact


def response(chain, forward, required, output):
    pool = chain.pool()
    sell, buy = (pool['token0'], pool['token1']) if forward else (pool['token1'], pool['token0'])
    block = {'chain_key': 'solana:localnet', 'number_or_slot': chain.head,
             'hash': chain.block(chain.head)['blockhash']}
    edge = {'pool_id': pool['pool_id'], 'protocol': pool['protocol'], 'to': buy, 'zero_for_one': forward}
    route = {'tokens': [sell, buy], 'amounts': [required, output], 'amount_in': required,
             'amount_out': output, 'edges': [edge]}
    return {
        'estimateOnly': True, 'chainKey': 'solana:localnet', 'kind': 'EXACT_OUT',
        'snapshotRef': {'block': block}, 'requiredSellAmount': required, 'buyAmount': output,
        'grossBuyAmount': output, 'inputBudget': str(int(required) * 2),
        'maxSellAmount': str(int(required) * 2), 'unusedInputBudget': required, 'refund': '0',
        'routes': [route],
    }


class SolanaFixtureExactOutTest(unittest.TestCase):
    def test_pinned_native_vectors_drive_both_wallet_free_directions(self):
        for protocol, chain, target, inputs in (
            ('raydium', raydium_smoke.Chain(), '1000', {True: '591', False: '1707'}),
            ('orca', orca_smoke.Chain(), '15000', {True: '15047', False: '15047'}),
        ):
            pool = chain.pool()
            seen = []

            def http(url, token, body):
                self.assertEqual((url, token), ('http://router/v1/quote-exact-out', 'test'))
                forward = body['sellToken'] == pool['token0']
                seen.append(forward)
                self.assertEqual(body, {
                    'kind': 'EXACT_OUT', 'chainKey': 'solana:localnet',
                    'sellToken': pool['token0' if forward else 'token1'],
                    'buyToken': pool['token1' if forward else 'token0'],
                    'buyAmount': target, 'maxSellAmount': str(2 * int(inputs[forward])),
                    'slippageBps': 50, 'constraints': {'maxHops': 1}, 'verification': 'FAST',
                })
                return 200, response(chain, forward, inputs[forward], target)

            with self.subTest(protocol=protocol), patch.object(exact, 'http', http):
                exact.check_exact_out('http://router', 'test', chain, protocol)
                self.assertCountEqual(seen, [True, False])

    def test_missing_conflicting_and_invalid_native_vectors(self):
        for protocol, pool in (('raydium', raydium_smoke.Chain().pool()), ('orca', orca_smoke.Chain().pool())):
            def case(forward, amount):
                if protocol == 'orca':
                    return dict(pool=dict(pool, chain_key='solana:mainnet-beta'), target='15000',
                                passed=True, zeroForOne=forward, requiredInput=amount, actualOutput='15000')
                return dict(pool=pool, target='1000', zero_for_one=forward,
                            expected={'amount_in': amount, 'amount_out': '1000'})

            valid = [case(True, '5'), case(False, '7')]
            wrong_pool = case(False, '7')
            wrong_pool['pool'] = dict(wrong_pool['pool'], fee_numerator=999)
            for cases in (valid[:1], [valid[0], wrong_pool], valid + [case(True, '8')],
                          valid + [case(1, '5')], valid + [case(False, '0')]):
                with self.subTest(protocol=protocol), self.assertRaises(RuntimeError):
                    exact.exact_out_inputs(cases, pool, protocol)

    def test_wrong_snapshot_budget_or_path_fails(self):
        chain = raydium_smoke.Chain()
        cases = [{'pool': chain.pool(), 'target': '1000', 'zero_for_one': direction,
                  'expected': {'amount_in': amount, 'amount_out': '1000'}}
                 for direction, amount in ((True, '591'), (False, '1707'))]
        for scope, field in (
            ('block', 'hash'), ('block', 'number_or_slot'), ('result', 'unusedInputBudget'),
            ('result', 'requiredSellAmount'), ('result', 'grossBuyAmount'), ('result', 'refund'),
            ('route', 'tokens'), ('route', 'amounts'), ('route', 'amount_in'), ('route', 'amount_out'),
            ('edge', 'pool_id'), ('edge', 'protocol'), ('edge', 'zero_for_one'), ('edge', 'to'),
        ):
            result = response(chain, True, '591', '1000')
            route = result['routes'][0]
            objects = dict(block=result['snapshotRef']['block'], result=result, route=route, edge=route['edges'][0])
            objects[scope][field] = None
            replies = [(200, result), (200, response(chain, False, '1707', '1000'))]
            with self.subTest(field=field), patch.object(exact, 'http', side_effect=replies), \
                    patch.object(Path, 'read_text', return_value=json.dumps({'cases': cases})), \
                    self.assertRaises(RuntimeError):
                exact.check_exact_out('http://router', 'test', chain, 'raydium')
