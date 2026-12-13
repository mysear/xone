#!/usr/bin/env python3
"""Check both Avalanche ExactOut directions with integer math, without an EVM."""

import argparse
import json
import re
from pathlib import Path

from enriched_grid_test import canonical
from grid_parity import read, require
from r01_public_catalog_capture import write_new


# Normal Go owner successor at 32617510. Pin the unmodified pools before
# the Rust fixture supplements V3 factory identity from the deployment catalog.
BLOCK_POOLS = 'bbca71404a2960054b38d7b3312c9b3738594bed861de826d9a77e1280e501c8'
REFERENCE = 'a00c5520b3528746e72e956c42af09ed0e77b39b265371d280d5a96e3666c9c3'
V3_FACTORY = '8e2e7189ed878d23159e2f650684b91220a4a69e433c59cf298653302b813b1b'
POLICY = 'AVALANCHE_LFJ_SINGLE_ROUTE_EXPLICIT_SURPLUS_EXTERNAL_FUNDING'
# Two splits, four parts and 30,000 ms in the fixed two-pool replay.
LIMITS = '54ade20f187b0b9d259d26071575e207be7053bfd9fb736a08140dca00b7bd70'
VIEWS = {
    'lfj-lb-v21@lfj-lb/v2.1.0-fee-oracle-1': '0165ca985b8061bab7ecf0bf85438c88e2593b727b846a7145ccfdc8c7b0c2cc',
    'uniswap-v3@uniswap-v3/core-1': '169f786315edaaf04f9b70f1f6631ff655658c1ad81e4e23ae23ea5f1b888d8c',
}


def ceil(n, d):
    return -(-n // d)


def v3_swap(pool, zero, out):
    """Exact output within one initialized-tick interval, prices in Q96."""
    core = pool['v3']
    scale = 1 << 96
    p = int(core['sqrt_price_x96'])
    liquidity = int(core['liquidity'])
    if zero:
        end = p - ceil(out * scale, liquidity)
        net = ceil(liquidity * scale * (p - end), p * end)
    else:
        end = ceil(liquidity * scale * p, liquidity * scale - out * p)
        net = ceil(liquidity * (end - p), scale)
    ticks = [t['tick'] for t in core['ticks']]
    low = max(t for t in ticks if t <= core['tick'])
    high = min(t for t in ticks if t > core['tick'])
    # This pinned interval has positive tick indices. Compare the squared
    # Q96 price to exact rational tick prices, leaving a rounding margin.
    require(0 <= low and (end - 1)**2 * 10000**low > scale**2 * 10001**low
            and end**2 * 10000**high < scale**2 * 10001**high, 'V3 tick crossing')
    den = pool['fee_denominator']
    return ceil(net * den, den - pool['fee_numerator']), out


def lfj_swap(pool, zero, out):
    """LB v2.1 getSwapIn and actual input-driven delivery in the active bin."""
    state = pool['lfj']
    params, step = int(state['parameters']), state['bin_step']

    def field(offset, width):
        return (params >> offset) & ((1 << width) - 1)

    active = field(232, 24)
    current, = (b for b in state['bins'] if b['id'] == active)
    reserve = int(current['reserve1' if zero else 'reserve0'])
    elapsed = state['timestamp'] - field(176, 40)
    reference, vol = field(152, 24), field(132, 20)
    if elapsed >= field(16, 12):
        reference = active
        vol = field(112, 20) * field(40, 14) // 10000 if elapsed < field(28, 12) else 0
    vol = min(field(92, 20), vol + abs(active - reference) * 10000)
    fee = field(0, 16) * step * 10**10 + ceil((vol * step)**2 * field(54, 24), 100)

    # LB's Q128 pow uses the reciprocal base before repeated squaring.
    scale, maximum = 1 << 128, (1 << 256) - 1
    exponent = active - (1 << 23)
    power = maximum // (scale + step * scale // 10000)
    price = scale
    for bit in reversed(bin(abs(exponent))[2:]):
        if bit == '1':
            price = price * power // scale
        power = power * power // scale
    if exponent > 0:
        price = maximum // price
    num, den = (price, scale) if zero else (scale, price)
    gross = ceil(ceil(out * den, num) * 10**18, 10**18 - fee)
    delivered = (gross - ceil(gross * fee, 10**18)) * num // den
    require(0 < out <= delivered < reserve, 'LFJ active bin insufficient')
    return gross, delivered


def verify(row, ref, first, second, target):
    req, q, plan = row['request'], row['response'], row['plan']
    sell, mid, buy = first['token0'], first['token1'], second['token0']
    require(req['chainKey'] == q['chainKey'] == 'evm:43114' and req['kind'] == q['kind'] == 'EXACT_OUT'
            and req['verification'] == 'FAST' and req['slippageBps'] == 0 and q['quoteId']
            and not q.get('estimateOnly') and q['snapshotRef'] == ref and q['scopeHash'] == ref['scope_hash']
            and req['sellToken'] == sell and req['buyToken'] == buy and second['token1'] == mid
            and req['caller'] == f'0x{51:040x}' and req['recipient'] == f'0x{52:040x}', 'request binding')
    math = {'lfj-lb-v21': lfj_swap, 'uniswap-v3': v3_swap}
    onward, gross = math[second['protocol']](second, False, target)
    paid, delivered = math[first['protocol']](first, True, onward)
    surplus = {mid: str(delivered - onward)} if delivered > onward else {}
    budget = 10**9
    require(paid <= budget and req['maxSellAmount'] == q['inputBudget'] == str(budget)
            and q['unusedInputBudget'] == str(budget - paid)
            and q['requiredSellAmount'] == q['consumedIn'] == q['maxSellAmount'] == str(paid)
            and q['minBuyAmount'] == q['buyAmount'] == req['buyAmount'] == str(target)
            and q['grossBuyAmount'] == str(gross) and q['outputSurplus'] == str(gross - target)
            and q['intermediateSurplus'] == surplus, 'quote amounts')
    edges, hops = [], []
    for pool, zero, token_in, token_out, spent, received in (
            (first, True, sell, mid, paid, delivered), (second, False, mid, buy, onward, gross)):
        require(q['quality']['pathPolicy'][pool['protocol']] == POLICY, 'path policy')
        edges.append(dict(pool_id=pool['pool_id'], protocol=pool['protocol'], zero_for_one=zero, to=token_out))
        hops.append(dict(poolId=pool['pool_id'], tokenIn=token_in, tokenOut=token_out, amountIn=str(spent),
                         amountDelivered=str(received), inputUnit='token-atom', outputUnit='token-atom'))
    hops[0].update(nextHopInput=str(onward), intermediateSurplus=str(delivered - onward))
    settlements = [dict(routeIndex=0, hops=hops, targetOutput=str(target), outputSurplus=str(gross - target))]
    require(canonical(q['routeSettlements']) == canonical(settlements) and q['routeSettlementHash'] == canonical(
        ['exact-out-route-settlement/v1', q['planHash'], settlements]), 'hop settlements')
    route = dict(edges=edges, tokens=[sell, mid, buy], factory='', amount_in=str(paid), amount_out=str(gross),
                 amounts=[str(paid), str(onward), str(gross)])
    allocation = dict(required_input=str(paid), target_output=str(target), input_budget=str(budget),
                      unused_input_budget=str(budget - paid), routes=[route])
    if surplus:
        route['intermediate_surplus'] = surplus
    if gross > target:
        route['target_output'] = str(target)
        allocation['gross_buy_amount'] = str(gross)
    context = dict(chain_key=req['chainKey'], caller=req['caller'], recipient=req['recipient'],
                   sell_token=sell, buy_token=buy, slippage_bps=0, deadline_ms=q['validity']['expiresAtMs'])
    expected = dict(engine=q['engineVersion'], context=context, snapshot=ref, allocation=allocation,
                    min_buy_amount=str(target), max_sell_amount=str(paid), economic_policy_hash=q['economicPolicyHash'])
    require(canonical(q['routes']) == canonical([route]) and canonical(expected) == q['planHash']
            and canonical(plan) == canonical(dict(expected, plan_hash=q['planHash'])), 'route or plan mismatch')
    return dict(plan_hash=q['planHash'], **settlements[0])


def verify_commitment(row, settlement, ordered_pools):
    req, q = row['request'], row['response']
    deadline = q['validity']['expiresAtMs']
    require(type(deadline) is int and q['snapshotRef']['block']['timestamp_ms'] < deadline < 1 << 64
            and q['quoteViewId'] == REFERENCE and q['protocolViewIds'] == VIEWS
            and q['verification']['level'] == 'INDICATIVE' and q['verification']['success'] is False
            and 'executionSelectionHash' not in q and q['refund'] == '0', 'LFJ/V3 FAST quote')
    # Mirror the exact-out request identity. The wire request omits the
    # null constraints field that the router includes when hashing.
    limits, policy = q['searchPolicyLimits'], q['economicPolicyHash']
    engine, strategy = 'xone-router-exact-out/0.1', 'REVERSE_TOKEN_BEAM_V66'
    search = canonical(dict(version=limits['policyVersion'], economicPolicyHash=policy, limits=limits,
                            exactInStrategy='FORWARD_TOKEN_BEAM_V41', exactOutStrategy=strategy))
    require(canonical(limits) == LIMITS and q['searchPolicyHash'] == search and q['engineVersion'] == engine
            and q['quality']['candidateSearch']['strategy'] == strategy, 'LFJ/V3 fixed search policy')
    require(set(req) == {'kind', 'chainKey', 'verification', 'slippageBps', 'caller', 'recipient',
                         'buyToken', 'sellToken', 'buyAmount', 'maxSellAmount'}
            and type(req['slippageBps']) is int, 'LFJ/V3 request fields')
    request_hash = canonical(dict(request=dict(req, constraints=None), view_id=REFERENCE, policy=policy,
                                  engine=engine, candidate_search=strategy, search_policy_hash=search))
    require(q['requestHash'] == request_hash, 'LFJ/V3 request hash')
    steps = [dict(routeIndex=0, hopIndex=i, poolId=p['pool_id'], protocol=p['protocol'],
                  adapterVersion=p['adapter_version'], protocolViewId=VIEWS[p['protocol'] + '@' + p['adapter_version']])
             for i, p in enumerate(ordered_pools)]
    first, second = settlement['hops']
    costs = dict(unavailableReason='CHAIN_FEE_MODEL_NOT_IMPLEMENTED', gasUnits=None, gasNative=None,
                 l1DataNative=None, approvalNative=None, totalNativeEstimate=None, feeBreakdown=[],
                 proposalActivationCostBuyToken='0', ignoredConfiguredActivationCostBuyToken='0',
                 configuredActivationCostApplied=False, deductedFromQuoteOutput=False,
                 chainFeeCompleteness='UNAVAILABLE', tokenValuationStatus='UNAVAILABLE')
    manifest = dict(version='xone-execution-binding/1', chainKey=req['chainKey'], mode=req['kind'],
                    planHash=settlement['plan_hash'], executionSelectionHash=None, requestHash=request_hash,
                    quoteViewId=REFERENCE, expiresAtMs=deadline, caller=req['caller'], recipient=req['recipient'],
                    sellToken=req['sellToken'], buyToken=req['buyToken'], consumedIn=first['amountIn'],
                    grossBuyAmount=second['amountDelivered'], minBuyAmount=settlement['targetOutput'],
                    maxSellAmount=first['amountIn'], refund='0', allowedProtocols=[p['protocol'] for p in ordered_pools],
                    touchedPoolIds=[p['pool_id'] for p in ordered_pools], steps=steps,
                    routesHash=canonical(q['routes']), costsHash=canonical(costs))
    commitment = canonical(manifest)
    require(canonical(q['costs']) == manifest['costsHash']
            and canonical(q['executionBinding']) == commitment == q['executionBindingHash'],
            'LFJ/V3 execution binding')
    identity = dict(request_hash=request_hash, plan_hash=settlement['plan_hash'], expires=deadline,
                    execution_binding_hash=commitment, route_settlement_hash=q['routeSettlementHash'])
    require(q['quoteId'] == 'xo-' + canonical(identity), 'LFJ/V3 quote ID')


def verify_build(row, settlement, pools):
    q, req = row['response'], row['request']
    build = dict(row['build'])
    build_hash = build.pop('buildHash')
    require(build_hash == canonical(build), 'LFJ/V3 build hash')
    require(all(build[k] == q[k] for k in (
        'quoteId', 'quoteViewId', 'snapshotRef', 'planHash', 'executionBindingHash',
        'routeSettlementHash', 'intermediateSurplus', 'outputSurplus',
    )) and build['quoteKind'] == q['kind'] and build['executionAdapterVersion'] == 'xone-lfj-v3/1'
            and build['costsHash'] == q['executionBinding']['costsHash'], 'LFJ/V3 build linkage')
    first, second = settlement['hops']
    owner, recipient = req['caller'], req['recipient']
    executor = build['binding']['executor']
    spender = executor['target']
    require(re.fullmatch('0x[0-9a-f]{40}', spender) and int(spender, 16) != 0
            and spender not in (owner, recipient, *pools, req['sellToken'], req['buyToken'], first['tokenOut'])
            and re.fullmatch('[0-9a-f]{64}', executor['code_sha256']) and int(executor['code_sha256'], 16),
            'LFJ/V3 executor')
    lfj_first = q['routes'][0]['edges'][0]['protocol'] == 'lfj-lb-v21'
    paid, onward = first['amountIn'], second['amountIn']
    delivered, gross = first['amountDelivered'], second['amountDelivered']
    words = (int(lfj_first), int(owner, 16), int(recipient, 16), int(paid), int(onward), int(delivered),
             int(settlement['targetOutput']), int(gross), (q['validity']['expiresAtMs'] - 1) // 1000)
    # execute(bool,address,address,uint256,uint256,uint256,uint256,uint256,uint256)
    tx = {'chain_key': req['chainKey'], 'from': owner, 'to': spender, 'value': '0',
          'data': '0xaf8363a6' + ''.join(f'{v:064x}' for v in words)}
    allowance = dict(token=req['sellToken'], owner=owner, spender=spender, amount=paid)
    expected = dict(transaction=tx, executor=executor, allowance=allowance, pool_state_hashes=pools,
                    max_input=paid, mid_input=onward, mid_delivered=delivered,
                    intermediate_surplus=first['intermediateSurplus'], min_output=settlement['targetOutput'],
                    expected_output=gross, output_surplus=settlement['outputSurplus'], lfj_first=lfj_first,
                    plan_hash=settlement['plan_hash'], binding_hash='')
    binding_hash = canonical(['lfj-v3/1', expected])
    expected['binding_hash'] = binding_hash
    require(build['bindingHash'] == binding_hash and canonical(build['binding']) == canonical(expected)
            and build['transaction'] == tx and build['recipient'] == recipient
            and build['intermediateSurplusRecipient'] == owner, 'LFJ/V3 binding or recipient')
    balance = dict(token=req['sellToken'], owner=owner, requiredInput=paid, status='UNKNOWN', authority='QUOTE_PLAN')
    require(build['callerBalance'] == dict(balance, observedBalance=None)
            and build['callerApproval'] == dict(balance, spender=spender, observedAllowance=None,
                scope='CALLER_ERC20_ALLOWANCE_FOR_QUOTED_INPUT', bindingHash=binding_hash,
                additionalApprovalNative=None) and build['executorFee'] == dict(amount='0', recipient=None)
            and build['authority'] == 'QUOTE_PLAN' and build['requiresSignature'] is True
            and all(build[k] is False for k in ('verified', 'ready', 'productionReady', 'deploymentVerified',
                                                'independentExecutionVerified', 'signed', 'submitted')),
            'LFJ/V3 funding or execution flags')
    settlement.update(build_hash=build_hash, binding_hash=binding_hash)


def verify_window(rows, last, require_build=False):
    forward, reverse = rows
    ref = last['reference']
    require(canonical(ref) == REFERENCE and canonical([ref['block'], last['pools']]) == BLOCK_POOLS,
            'unexpected Avalanche snapshot')
    v3, lfj = last['pools']
    settlements = [verify(forward, ref, lfj, v3, 1_000_000), verify(reverse, ref, v3, lfj, 1_000)]
    if require_build:
        enriched = dict(v3, v3=dict(v3['v3'], factory_code_sha256=V3_FACTORY))
        pools = {pool['pool_id']: canonical(pool) for pool in (lfj, enriched)}
        for row, settlement, order in zip(rows, settlements, [(lfj, v3), (v3, lfj)], strict=True):
            verify_commitment(row, settlement, order)
            verify_build(row, settlement, pools)
        require(forward['build']['binding']['executor'] == reverse['build']['binding']['executor'],
                'LFJ/V3 executor mismatch')
    return settlements


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('quotes', 'window', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--require-build', action='store_true', help='also verify both unsigned HTTP builds')
    args = parser.parse_args()
    orders, sha = read(args.quotes)
    report, window_sha = read(args.window)
    last = report['successors'][-1]
    ref = last['reference']
    rows = verify_window(orders, last, args.require_build)
    result = dict(engine='AVALANCHE_ACTIVE_BIN_SINGLE_TICK_INTERVAL_INTEGER_MATH', block=ref['block'],
                  quotes_sha256=sha, window_sha256=window_sha, block_pools_sha256=BLOCK_POOLS,
                  v3_factory_sha256=V3_FACTORY, v3_factory_source='chain-parser-go/internal/config/provider_catalog_template.go',
                  vm_executed=False, rows=rows, passed=True)
    write_new(args.output, (json.dumps(result, indent=2) + '\n').encode())
    print('Verified both Avalanche paths, plans and hop surpluses with integer math only.')


if __name__ == '__main__':
    main()
