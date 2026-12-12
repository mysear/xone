#!/usr/bin/env python3
"""Check both Avalanche ExactOut directions with integer math, without an EVM."""

import argparse
import json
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
    require(q['routeSettlements'] == settlements and q['routeSettlementHash'] == canonical(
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
    require(q['routes'] == [route] and canonical(expected) == q['planHash']
            and plan == dict(expected, plan_hash=q['planHash']), 'route or plan mismatch')
    return dict(plan_hash=q['planHash'], **settlements[0])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('quotes', 'window', 'output'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    (forward, reverse), sha = read(args.quotes)
    report, window_sha = read(args.window)
    last = report['successors'][-1]
    ref = last['reference']
    require(canonical(ref) == REFERENCE and canonical([ref['block'], last['pools']]) == BLOCK_POOLS,
            'unexpected Avalanche snapshot')
    v3, lfj = last['pools']
    rows = [verify(forward, ref, lfj, v3, 1_000_000), verify(reverse, ref, v3, lfj, 1_000)]
    result = dict(engine='AVALANCHE_ACTIVE_BIN_SINGLE_TICK_INTERVAL_INTEGER_MATH', block=ref['block'],
                  quotes_sha256=sha, window_sha256=window_sha, block_pools_sha256=BLOCK_POOLS,
                  v3_factory_sha256=V3_FACTORY, v3_factory_source='chain-parser-go/internal/config/provider_catalog_template.go',
                  vm_executed=False, rows=rows, passed=True)
    write_new(args.output, (json.dumps(result, indent=2) + '\n').encode())
    print('Verified both Avalanche paths, plans and hop surpluses with integer math only.')


if __name__ == '__main__':
    main()
