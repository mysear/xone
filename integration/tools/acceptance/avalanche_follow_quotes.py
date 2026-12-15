"""Per-publication Avalanche checks within the V3 tick and LFJ active bin."""
from enriched_grid_test import canonical
from grid_avalanche_paths import lfj_swap, v3_swap
from grid_parity import require
from r01_public_catalog_evm_process import read_http


MATH = {'lfj-lb-v21': lfj_swap, 'uniswap-v3': v3_swap}


def _paths(snapshot):
    v3, = (p for p in snapshot['pools'] if p['protocol'] == 'uniswap-v3')
    lfj, = (p for p in snapshot['pools'] if p['protocol'] == 'lfj-lb-v21')
    require(len(snapshot['pools']) == 2 and v3['token1'] == lfj['token1']
            and len({v3['token0'], lfj['token0'], v3['token1']}) == 3, 'AVALANCHE_POOL_PAIR')
    # Ordered path, ExactIn payment, ExactOut target, liquidity required.
    yield [(v3, True)], 1_000_000, 1_000_000, True
    yield [(v3, False)], 1_000_000, 1_000_000, True
    funded = bool(lfj['lfj']['bins'])
    yield [(lfj, True)], 1000, 301828, funded
    yield [(lfj, False)], 100000, 329, funded
    if funded:
        yield [(lfj, True), (v3, False)], 3315, 1_000_000, True
        yield [(v3, True), (lfj, False)], 303375, 1000, True


def _requests(path, payment, target):
    first, zero = path[0]
    last, forward = path[-1]
    common = dict(chainKey='evm:43114', sellToken=first['token0' if zero else 'token1'],
                  buyToken=last['token1' if forward else 'token0'], verification='FAST',
                  constraints=dict(maxHops=len(path)), caller=f'0x{51:040x}', recipient=f'0x{52:040x}')
    yield '/v1/quote', dict(common, kind='EXACT_IN', sellAmount=str(payment), slippageBps=50)
    yield '/v1/quote-exact-out', dict(common, kind='EXACT_OUT', buyAmount=str(target),
                                      maxSellAmount=str(10**9), slippageBps=0)


def _fills(path, request):
    exact_in = request['kind'] == 'EXACT_IN'
    amount = int(request['sellAmount'] if exact_in else request['buyAmount'])
    fills = []
    for pool, zero in (path if exact_in else reversed(path)):
        paid, delivered = MATH[pool['protocol']](pool, zero, amount, exact_in=exact_in)
        fills.append((paid, delivered))
        amount = delivered if exact_in else paid
    return fills if exact_in else fills[::-1]


def _verify(ref, path, request, quote):
    return verify_fills(ref, path, request, quote, _fills(path, request))


def verify_fills(ref, path, request, quote, fills):
    binding = quote['executionBinding']
    require(quote['snapshotRef'] == ref and quote['scopeHash'] == ref['scope_hash']
            and quote['chainKey'] == request['chainKey'] == ref['block']['chain_key']
            and quote['kind'] == request['kind'] and quote['quoteId'] and quote['planHash']
            and quote['executionBindingHash'] and binding['caller'] == request['caller']
            and binding['recipient'] == request['recipient'] and binding['requestHash'] == quote['requestHash']
            and binding['quoteViewId'] == quote['quoteViewId'] and quote['quoteViewId'], 'FOLLOW_BINDING')
    amounts = [str(paid) for paid, _ in fills] + [str(fills[-1][1])]
    paid, gross = amounts[0], amounts[-1]
    edges = [dict(pool_id=p['pool_id'], protocol=p['protocol'], zero_for_one=zero,
                  to=p['token1' if zero else 'token0']) for p, zero in path]
    tokens = [request['sellToken']] + [edge['to'] for edge in edges]
    route, = quote['routes']
    exact_in = request['kind'] == 'EXACT_IN'
    selected = route['path'] if exact_in else route
    require(selected['tokens'] == tokens and tokens[-1] == request['buyToken'] and selected['edges'] == edges
            and route['amount_in'] == paid == selected['amount_in'] == quote['consumedIn']
            and route['amount_out'] == gross == selected['amount_out'] == quote['grossBuyAmount']
            and quote['refund'] == '0', 'FOLLOW_ROUTE_AMOUNTS')
    if exact_in:
        require(quote['sellAmount'] == paid == request['sellAmount']
                and quote['minBuyAmount'] == str(int(gross) * (10000 - request['slippageBps']) // 10000),
                'FOLLOW_EXACT_IN')
        settlement = dict(routeIndex=0, tokens=tokens, amounts=amounts, amountUnits=['token-atom'] * len(tokens))
        version = 'exact-in-route-settlement/v1'
    else:
        target = request['buyAmount']
        excess = str(int(gross) - int(target))
        surplus, hops = {}, []
        for i, ((pool, _), (spent, delivered)) in enumerate(zip(path, fills, strict=True)):
            hop = dict(poolId=pool['pool_id'], tokenIn=tokens[i], tokenOut=tokens[i+1], amountIn=str(spent),
                       amountDelivered=str(delivered), inputUnit='token-atom', outputUnit='token-atom')
            if i + 1 < len(path):
                delta = delivered - fills[i+1][0]
                hop.update(nextHopInput=amounts[i+1], intermediateSurplus=str(delta))
                if delta:
                    surplus[tokens[i+1]] = str(delta)
            hops.append(hop)
        require(quote['requiredSellAmount'] == paid == quote['maxSellAmount'] and route['amounts'] == amounts
                and quote['buyAmount'] == target == quote['minBuyAmount']
                and quote['inputBudget'] == request['maxSellAmount']
                and quote['unusedInputBudget'] == str(int(request['maxSellAmount']) - int(paid))
                and quote['outputSurplus'] == excess and quote['intermediateSurplus'] == surplus
                and route.get('intermediate_surplus', {}) == surplus, 'FOLLOW_EXACT_OUT')
        settlement = dict(routeIndex=0, hops=hops, targetOutput=target, outputSurplus=excess)
        version = 'exact-out-route-settlement/v1'
    if not exact_in or len(path) > 1 or 'routeSettlements' in quote or 'routeSettlementHash' in quote:
        require(quote['routeSettlements'] == [settlement] and
                quote['routeSettlementHash'] == canonical([version, quote['planHash'], [settlement]]),
                'FOLLOW_SETTLEMENT')
    return dict(request=request, quote=quote, reference_fills=fills)


def _rejection(request, reply, status, error):
    require(reply['status'] == status and reply['body']['error'] == error,
            f'FOLLOW_EXPECTED_{error}: {str(reply)[:280]}')
    return dict(request=request, reply=reply)


def check_unavailable(snapshot, router_url, token):
    rejected = []
    for path, payment, target, _ in _paths(snapshot):
        if path[0][0]['protocol'] != 'uniswap-v3' or len(path) != 1:
            continue
        for url, request in _requests(path, payment, target):
            reply = read_http(router_url + url, token, request)
            rejected.append(_rejection(request, reply, 503, 'CHAIN_NOT_READY'))
    return rejected


def check_snapshot(snapshot, router_url, token):
    rows, rejected = [], []
    for path, payment, target, available in _paths(snapshot):
        for url, request in _requests(path, payment, target):
            reply = read_http(router_url + url, token, request)
            if not available:
                rejected.append(_rejection(request, reply, 404, 'NO_ROUTE'))
                continue
            require(reply['status'] == 200, f'FOLLOW_QUOTE: {str(reply)[:280]}')
            rows.append(_verify(snapshot['reference'], path, request, reply['body']))
    view, = {row['quote']['quoteViewId'] for row in rows}
    return dict(reference=snapshot['reference'], view=view, funded=not rejected, rows=rows, rejected=rejected)
