"""Compare wallet-free local RPC quotes with pinned native ExactOut vectors."""
import json

from infrastructure import ROOT
from smoke import http
from solana_fixture_rpc import check_single_pool_route


TARGETS = {'raydium': '1000', 'orca': '15000'}


def exact_out_inputs(cases, pool, protocol):
    target = TARGETS[protocol]
    # The native Orca vectors use the mainnet namespace for the same fixed pool.
    reference = dict(pool, chain_key='solana:mainnet-beta') if protocol == 'orca' else pool
    inputs = {}
    for case in cases:
        if case['target'] != target or case['pool'] != reference:
            continue
        if protocol == 'orca':
            direction = case['zeroForOne']
            passed = case['passed'] is True
            required, output = case.get('requiredInput'), case.get('actualOutput')
        else:
            direction = case['zero_for_one']
            expected = case['expected']
            passed = expected.get('reverted', False) is False
            required, output = expected.get('amount_in'), expected.get('amount_out')
        if (not passed or type(direction) is not bool or output != target
                or not isinstance(required, str) or not required.isascii()
                or not required.isdecimal() or required.startswith('0')):
            raise RuntimeError(f'invalid {protocol} native ExactOut vector for {direction}')
        if inputs.setdefault(direction, required) != required:
            raise RuntimeError(f'conflicting {protocol} native ExactOut inputs for {direction}')
    if inputs.keys() != {True, False}:
        raise RuntimeError(f'missing {protocol} native ExactOut direction')
    return inputs


def check_exact_out(router, token, chain, protocol):
    pool = chain.pool()
    cases = json.loads((ROOT / f'integration/test/contracts/{protocol}-exact-out.json').read_text())['cases']
    target = TARGETS[protocol]
    slot = chain.head
    blockhash = chain.block(slot)['blockhash']
    for forward, required in exact_out_inputs(cases, pool, protocol).items():
        sell, buy = (pool['token0'], pool['token1']) if forward else (pool['token1'], pool['token0'])
        maximum = str(int(required) * 2)
        request = {
            'chainKey': 'solana:localnet', 'kind': 'EXACT_OUT', 'sellToken': sell, 'buyToken': buy,
            'buyAmount': target, 'maxSellAmount': maximum, 'slippageBps': 50,
            'verification': 'FAST', 'constraints': {'maxHops': 1},
        }
        code, result = http(router + '/v1/quote-exact-out', token, request)
        if code != 200:
            raise RuntimeError(f'{router}: {protocol} ExactOut returned {code}: {result}')
        block = result['snapshotRef']['block']
        if (result.get('estimateOnly') is not True or result['kind'] != 'EXACT_OUT'
                or result['chainKey'] != 'solana:localnet' or block['chain_key'] != 'solana:localnet'
                or block['number_or_slot'] != slot or block['hash'] != blockhash
                or result['requiredSellAmount'] != required or result['buyAmount'] != target
                or result['grossBuyAmount'] != target or result['inputBudget'] != maximum
                or result['maxSellAmount'] != maximum or result['refund'] != '0'
                or result['unusedInputBudget'] != str(int(maximum) - int(required))):
            raise RuntimeError(f'{router}: {protocol} ExactOut differs from native input {required}: {result}')
        check_single_pool_route(router, result, pool, forward, required, target)
