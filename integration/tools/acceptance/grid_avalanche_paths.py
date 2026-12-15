#!/usr/bin/env python3
"""Check both Avalanche route directions and amount modes without an EVM."""

import argparse
import json
import os
import re
from functools import lru_cache
from pathlib import Path

from enriched_grid_test import canonical
from grid_parity import read, require
from joint_quote_window import BOUNDED_SEARCH_LIMITS, GRID_EDGE_POLICIES, audit_search_policy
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


@lru_cache(maxsize=16)
def _tick_price(tick):
    require(-887272 <= tick <= 887272, 'V3 tick bound')
    numerator, denominator = (10001, 10000) if tick >= 0 else (10000, 10001)
    return numerator**abs(tick) << 192, denominator**abs(tick)


def v3_step(pool, zero, amount, *, exact_in=False):
    """One initialized-tick interval, prices in Q96."""
    core = pool['v3']
    scale = 1 << 96
    p = int(core['sqrt_price_x96'])
    liquidity = int(core['liquidity'])
    den = pool['fee_denominator']
    rate = den - pool['fee_numerator']
    if exact_in:
        net = amount * rate // den
        if zero:
            end = ceil(liquidity * scale * p, liquidity * scale + net * p)
            out = liquidity * (p - end) // scale
        else:
            end = p + net * scale // liquidity
            out = liquidity * scale * (end - p) // (p * end)
        paid = amount
    else:
        out = amount
        if zero:
            end = p - ceil(out * scale, liquidity)
            net = ceil(liquidity * scale * (p - end), p * end)
        else:
            end = ceil(liquidity * scale * p, liquidity * scale - out * p)
            net = ceil(liquidity * (end - p), scale)
        paid = ceil(net * den, rate)
    ticks = [t['tick'] for t in core['ticks']]
    low = max(t for t in ticks if t <= core['tick'])
    high = min(t for t in ticks if t > core['tick'])
    # Compare squared Q96 prices to exact rational tick prices.
    lower, lower_den = _tick_price(low)
    upper, upper_den = _tick_price(high)
    require(end > 1 and (end - 1)**2 * lower_den > lower
            and end**2 * upper_den < upper, 'V3 tick crossing')
    require(paid > 0 and out > 0, 'V3 empty fill')
    # A partial ExactIn step charges any rounding residue as fee.
    consumed = (ceil(liquidity * scale * (p - end), p * end) if zero
                else ceil(liquidity * (end - p), scale))
    require(0 < consumed <= paid, 'V3 input conservation')
    return paid, out, paid - consumed


def v3_swap(pool, zero, amount, *, exact_in=False):
    paid, out, _ = v3_step(pool, zero, amount, exact_in=exact_in)
    return paid, out


def lfj_swap(pool, zero, amount, *, exact_in=False):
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
    gross = amount if exact_in else ceil(ceil(amount * den, num) * 10**18, 10**18 - fee)
    delivered = (gross - ceil(gross * fee, 10**18)) * num // den
    require(0 < delivered < reserve and (exact_in or delivered >= amount), 'LFJ active bin insufficient')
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


def verify_exact_in(row, ref, first, second, paid):
    req, q, plan = row['request'], row['response'], row['plan']
    sell, mid, buy = first['token0'], first['token1'], second['token0']
    require(req['chainKey'] == q['chainKey'] == 'evm:43114' and req['kind'] == q['kind'] == 'EXACT_IN'
            and req['verification'] == 'FAST' and req['slippageBps'] == 50 and q['quoteId']
            and not q.get('estimateOnly') and q['snapshotRef'] == ref and q['scopeHash'] == ref['scope_hash']
            and req['sellToken'] == sell and req['buyToken'] == buy and second['token1'] == mid
            and req['caller'] == f'0x{51:040x}' and req['recipient'] == f'0x{52:040x}', 'ExactIn request')
    math = {'lfj-lb-v21': lfj_swap, 'uniswap-v3': v3_swap}
    _, onward = math[first['protocol']](first, True, paid, exact_in=True)
    _, gross = math[second['protocol']](second, False, onward, exact_in=True)
    minimum = gross * (10_000 - req['slippageBps']) // 10_000
    require(req['sellAmount'] == q['sellAmount'] == q['consumedIn'] == str(paid)
            and q['minBuyAmount'] == str(minimum) and q['grossBuyAmount'] == str(gross)
            and q['refund'] == '0' and not {'outputSurplus', 'intermediateSurplus', 'maxSellAmount'} & q.keys(),
            'ExactIn amounts')
    tokens = [sell, mid, buy]
    amounts = [str(paid), str(onward), str(gross)]
    pools = [first, second]
    edges = [dict(pool_id=p['pool_id'], protocol=p['protocol'], zero_for_one=i == 0, to=tokens[i+1])
             for i, p in enumerate(pools)]
    path = dict(edges=edges, tokens=tokens, amount_in=str(paid), amount_out=str(gross))
    routes = [dict(path=path, amount_in=str(paid), amount_out=str(gross))]
    allocation = dict(sell_amount=str(paid), gross_buy_amount=str(gross), net_buy_amount=str(gross),
                      refund='0', routes=routes)
    context = dict(chain_key=req['chainKey'], caller=req['caller'], recipient=req['recipient'],
                   sell_token=sell, buy_token=buy, slippage_bps=50, deadline_ms=q['validity']['expiresAtMs'])
    expected = dict(context=context, snapshot=ref, allocation=allocation,
                    min_buy_amount=str(minimum), economic_policy_hash=q['economicPolicyHash'])
    require(canonical(q['routes']) == canonical(routes) and canonical(expected) == q['planHash']
            and canonical(plan) == canonical(dict(expected, plan_hash=q['planHash'])), 'ExactIn route or plan')
    settlements = [dict(routeIndex=0, tokens=tokens, amounts=amounts, amountUnits=['token-atom'] * 3)]
    require(canonical(q['routeSettlements']) == canonical(settlements) and q['routeSettlementHash'] == canonical(
        ['exact-in-route-settlement/v1', q['planHash'], settlements]), 'ExactIn hop settlements')
    return dict(plan_hash=q['planHash'], **settlements[0])


def verify_commitment(row, settlement, ordered_pools):
    req, q = row['request'], row['response']
    deadline = q['validity']['expiresAtMs']
    require(type(deadline) is int and q['snapshotRef']['block']['timestamp_ms'] < deadline < 1 << 64
            and q['quoteViewId'] == REFERENCE and q['protocolViewIds'] == VIEWS
            and q['verification']['level'] == 'INDICATIVE' and q['verification']['success'] is False
            and 'executionSelectionHash' not in q and q['refund'] == '0', 'LFJ/V3 FAST quote')
    exact_in = req['kind'] == 'EXACT_IN'
    # Mirror the request identity. The wire request omits the
    # null constraints field that the router includes when hashing.
    limits, policy = q['searchPolicyLimits'], q['economicPolicyHash']
    audit_search_policy(q)
    engine = 'xone-router/0.1' if exact_in else 'xone-router-exact-out/0.1'
    strategy, search = q['quality']['candidateSearch']['strategy'], q['searchPolicyHash']
    # Compare to the original /207 limits after checking the actual commitment.
    base = limits
    if limits['policyVersion'] in GRID_EDGE_POLICIES:
        base = dict(limits, policyVersion='quote-search-policy/207',
                    finalCandidateRetentionPolicy='KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT',
                    candidatePairProbePolicy='BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_AND_TAILS')
        for key in (*BOUNDED_SEARCH_LIMITS, 'minIntermediateDegree', 'exactInSharedTripleRefinement',
                    'sharedTripleNeighborhood', 'sharedTripleReserveSeeds', 'sharedPairReserveSeeds',
                    'sharedV2BranchTripleSeed'):
            base.pop(key, None)
    require(canonical(base) == LIMITS and q['engineVersion'] == engine, 'LFJ/V3 fixed search policy')
    amount_fields = {'sellAmount'} if exact_in else {'buyAmount', 'maxSellAmount'}
    require(set(req) == {'kind', 'chainKey', 'verification', 'slippageBps', 'caller', 'recipient',
                         'buyToken', 'sellToken'} | amount_fields
            and type(req['slippageBps']) is int, 'LFJ/V3 request fields')
    request_hash = canonical(dict(request=dict(req, constraints=None), view_id=REFERENCE, policy=policy,
                                  engine=engine, candidate_search=strategy, search_policy_hash=search))
    require(q['requestHash'] == request_hash, 'LFJ/V3 request hash')
    steps = [dict(routeIndex=0, hopIndex=i, poolId=p['pool_id'], protocol=p['protocol'],
                  adapterVersion=p['adapter_version'], protocolViewId=VIEWS[p['protocol'] + '@' + p['adapter_version']])
             for i, p in enumerate(ordered_pools)]
    costs = dict(unavailableReason='CHAIN_FEE_MODEL_NOT_IMPLEMENTED', gasUnits=None, gasNative=None,
                 l1DataNative=None, approvalNative=None, totalNativeEstimate=None, feeBreakdown=[],
                 proposalActivationCostBuyToken='0', ignoredConfiguredActivationCostBuyToken='0',
                 configuredActivationCostApplied=False, deductedFromQuoteOutput=False,
                 chainFeeCompleteness='UNAVAILABLE', tokenValuationStatus='UNAVAILABLE')
    manifest = dict(version='xone-execution-binding/1', chainKey=req['chainKey'], mode=req['kind'],
                    planHash=settlement['plan_hash'], executionSelectionHash=None, requestHash=request_hash,
                    quoteViewId=REFERENCE, expiresAtMs=deadline, caller=req['caller'], recipient=req['recipient'],
                    sellToken=req['sellToken'], buyToken=req['buyToken'], consumedIn=q['consumedIn'],
                    grossBuyAmount=q['grossBuyAmount'], minBuyAmount=q['minBuyAmount'],
                    maxSellAmount=None if exact_in else q['consumedIn'], refund='0',
                    allowedProtocols=[p['protocol'] for p in ordered_pools],
                    touchedPoolIds=[p['pool_id'] for p in ordered_pools], steps=steps,
                    routesHash=canonical(q['routes']), costsHash=canonical(costs))
    commitment = canonical(manifest)
    require(canonical(q['costs']) == manifest['costsHash']
            and canonical(q['executionBinding']) == commitment == q['executionBindingHash'],
            'LFJ/V3 execution binding')
    identity = dict(request_hash=request_hash, plan_hash=settlement['plan_hash'], expires=deadline,
                    execution_binding_hash=commitment, route_settlement_hash=q['routeSettlementHash'])
    require(q['quoteId'] == ('' if exact_in else 'xo-') + canonical(identity), 'LFJ/V3 quote ID')


def verify_build(row, settlement, pools):
    q, req = row['response'], row['request']
    build = dict(row['build'])
    build_hash = build.pop('buildHash')
    require(build_hash == canonical(build), 'LFJ/V3 build hash')
    require(all(build[k] == q[k] for k in (
        'quoteId', 'quoteViewId', 'snapshotRef', 'planHash', 'executionBindingHash',
        'routeSettlementHash',
    )) and build['intermediateSurplus'] == q.get('intermediateSurplus', {})
            and build['outputSurplus'] == q.get('outputSurplus', '0')
            and build['quoteKind'] == q['kind'] and build['executionAdapterVersion'] == 'xone-lfj-v3/1'
            and build['costsHash'] == q['executionBinding']['costsHash'], 'LFJ/V3 build linkage')
    owner, recipient = req['caller'], req['recipient']
    executor = build['binding']['executor']
    spender = executor['target']
    exact_in = req['kind'] == 'EXACT_IN'
    path = q['routes'][0]['path'] if exact_in else q['routes'][0]
    require(re.fullmatch('0x[0-9a-f]{40}', spender) and int(spender, 16) != 0
            and spender not in (owner, recipient, *pools, *path['tokens'])
            and re.fullmatch('[0-9a-f]{64}', executor['code_sha256']) and int(executor['code_sha256'], 16),
            'LFJ/V3 executor')
    lfj_first = path['edges'][0]['protocol'] == 'lfj-lb-v21'
    if exact_in:
        paid, onward, gross = settlement['amounts']
        delivered, surplus = onward, '0'
        selector, amounts = '0x7a420978', (paid, q['minBuyAmount'])
    else:
        first, second = settlement['hops']
        paid, onward = first['amountIn'], second['amountIn']
        delivered, gross = first['amountDelivered'], second['amountDelivered']
        surplus = first['intermediateSurplus']
        selector, amounts = '0xaf8363a6', (paid, onward, delivered, q['minBuyAmount'], gross)
    words = (int(lfj_first), int(owner, 16), int(recipient, 16), *map(int, amounts),
             (q['validity']['expiresAtMs'] - 1) // 1000)
    tx = {'chain_key': req['chainKey'], 'from': owner, 'to': spender, 'value': '0',
          'data': selector + ''.join(f'{v:064x}' for v in words)}
    allowance = dict(token=req['sellToken'], owner=owner, spender=spender, amount=paid)
    expected = dict(transaction=tx, executor=executor, allowance=allowance, pool_state_hashes=pools,
                    max_input=paid, mid_input=onward, mid_delivered=delivered,
                    intermediate_surplus=surplus, min_output=q['minBuyAmount'],
                    expected_output=gross, output_surplus=q.get('outputSurplus', '0'), lfj_first=lfj_first,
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


def unsigned_transaction(call):
    """Encode the fixed empty-access-list type 2 transaction independently."""
    def encode(raw, prefix=128):
        size = len(raw)
        if prefix == 128 and size == 1 and raw[0] < 128:
            return raw
        if size < 56:
            return bytes([prefix + size]) + raw
        n = (size.bit_length() + 7) // 8
        return bytes([prefix + 55 + n]) + size.to_bytes(n, 'big') + raw

    def quantity(name):
        n = int(call[name], 16)
        return encode(n.to_bytes((n.bit_length() + 7) // 8, 'big'))

    fields = [quantity(k) for k in ('chainId', 'nonce', 'maxPriorityFeePerGas', 'maxFeePerGas', 'gas')]
    fields.extend((encode(bytes.fromhex(call['to'][2:])), quantity('value'),
                   encode(bytes.fromhex(call['data'][2:])), encode(b'', 192)))
    return '0x02' + encode(b''.join(fields), 192).hex()


def verify_rpc(row, settlement, header):
    build, rpc, req = row['build'], row['rpc'], row['request']
    require(set(rpc) == {'funding', 'simulation', 'latest', 'call', 'latestCall'}, 'LFJ/V3 RPC matrix')
    tx, binding = build['transaction'], build['binding']
    budget = req['sellAmount'] if req['kind'] == 'EXACT_IN' else req['maxSellAmount']
    call = {k: tx[k] for k in ('from', 'to', 'data')}
    call.update(value='0x0', gas=hex(5_000_000))
    head = '0x' + 'dd' * 32
    gas, limit, base, cap, tip = 500_000, 600_000, 25_000_000_000, 30_000_000_000, 100_000_000
    latest_call = dict(call, type='0x2', chainId=hex(43114), nonce='0x9', gas=hex(limit),
                       maxFeePerGas=hex(cap), maxPriorityFeePerGas=hex(tip), accessList=[])
    for key, payload, block in [('call', call, header['hash']), ('latestCall', latest_call, head)]:
        require(canonical(rpc[key]) == canonical([payload, dict(blockHash=block, requireCanonical=True)]),
                'LFJ/V3 pinned ' + key)
    for mode in ('funding', 'simulation', 'latest'):
        latest = mode == 'latest'
        authority = 'LATEST_BLOCK_RPC' if latest else 'FIXED_BLOCK_RPC'
        blockers = ['PRE_SUBMISSION_RECHECK_REQUIRED'] if latest else ['LIVE_STATE_CHECK_REQUIRED', 'NATIVE_FEES_UNVERIFIED']
        expected = dict(build, authority=authority, deploymentVerified=True, callerNativeBalance=str(10**18),
                        callerBalance=dict(build['callerBalance'], status='SUFFICIENT', authority=authority,
                                           observedBalance=budget),
                        callerApproval=dict(build['callerApproval'], status='SUFFICIENT', authority=authority,
                                            observedAllowance=binding['max_input'], additionalApprovalNative='0'),
                        blockers=['INDEPENDENT_EXECUTION_REQUIRED', *blockers])
        del expected['buildHash']
        if mode != 'funding':
            block = head if latest else header['hash']
            expected['lfjSimulation'] = dict(
                status='SUCCEEDED', reason=None, spent=binding['max_input'], received=binding['expected_output'],
                intermediateSurplus=binding['intermediate_surplus'], blockHash=block,
                latest=dict(number=header['number_or_slot'] + int(latest), hash=block, isSnapshot=not latest),
                gasEstimate=dict(blockHash=block, gasUnits=gas, baseFeePerGas=str(base), estimatedBaseFee=str(base * gas)),
                nativeBalanceCoversBaseFee=True)
        if latest:
            expected['lfjSimulation'].update(scope='SINGLE_RPC_PINNED_LATEST', quoteBlockHash=header['hash'])
            expected['lfjFees'] = dict(
                unsignedTransaction=unsigned_transaction(latest_call), status='ESTIMATED', nonce='9', gasLimit=str(limit),
                maxFeePerGas=str(cap), maxPriorityFeePerGas=str(tip), baseFee=str(base * gas), priorityFee=str(tip * gas),
                totalFee=str((base + tip) * gas), maximumFunding=str(limit * cap), nativeBalanceCoversMaximum=True)
        expected['buildHash'] = canonical(expected)
        require(canonical(expected) == canonical(rpc[mode]), 'LFJ/V3 RPC ' + mode)
        settlement[mode + '_hash'] = expected['buildHash']


def verify_window(rows, last, require_build=False, require_both=False, require_rpc=False):
    require_rpc = require_rpc or bool(os.getenv('XONE_LFJ_V3_RUNTIME')) or any('rpc' in row for row in rows)
    require_both = require_both or require_rpc
    require(len(rows) == 4 or (not require_both and len(rows) == 2), 'Avalanche order matrix')
    forward, reverse = rows[:2]
    ref = last['reference']
    require(canonical(ref) == REFERENCE and canonical([ref['block'], last['pools']]) == BLOCK_POOLS,
            'unexpected Avalanche snapshot')
    v3, lfj = last['pools']
    settlements = [verify(forward, ref, lfj, v3, 1_000_000), verify(reverse, ref, v3, lfj, 1_000)]
    orders = [(lfj, v3), (v3, lfj)]
    if len(rows) == 4:
        settlements.extend(verify_exact_in(row, ref, first, second, paid)
                           for row, (first, second), paid in zip(rows[2:], orders, [3315, 303375], strict=True))
        orders *= 2
    if require_build or require_both:
        require(len({r['response']['searchPolicyLimits']['policyVersion'] for r in rows}) == 1,
                'mixed Avalanche search policies')
        enriched = dict(v3, v3=dict(v3['v3'], factory_code_sha256=V3_FACTORY))
        pools = {pool['pool_id']: canonical(pool) for pool in (lfj, enriched)}
        for row, settlement, order in zip(rows, settlements, orders, strict=True):
            verify_commitment(row, settlement, order)
            verify_build(row, settlement, pools)
            if require_rpc:
                require('rpc' in row, 'missing LFJ/V3 RPC evidence')
                verify_rpc(row, settlement, ref['block'])
        require(all(row['build']['binding']['executor'] == forward['build']['binding']['executor'] for row in rows),
                'LFJ/V3 executor mismatch')
    return settlements


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('quotes', 'window', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--require-build', action='store_true', help='also verify unsigned HTTP builds')
    parser.add_argument('--require-both', action='store_true', help='require both directions and modes with builds')
    parser.add_argument('--require-rpc', action='store_true', help='require four orders with pinned RPC checks')
    args = parser.parse_args()
    orders, sha = read(args.quotes)
    report, window_sha = read(args.window)
    last = report['successors'][-1]
    ref = last['reference']
    rows = verify_window(orders, last, args.require_build, args.require_both, args.require_rpc)
    result = dict(engine='AVALANCHE_ACTIVE_BIN_SINGLE_TICK_INTERVAL_INTEGER_MATH', block=ref['block'],
                  quotes_sha256=sha, window_sha256=window_sha, block_pools_sha256=BLOCK_POOLS,
                  v3_factory_sha256=V3_FACTORY, v3_factory_source='chain-parser-go/internal/config/provider_catalog_template.go',
                  vm_executed=False, rows=rows, passed=True)
    write_new(args.output, (json.dumps(result, indent=2) + '\n').encode())
    print('Verified both Avalanche paths, plans and hop surpluses with integer math only.')


if __name__ == '__main__':
    main()
