"""Reconstruct ordered Base 63180533 FAST commitments independently of pool execution."""
from grid_commitment import _amount, _hash, _require, _verify
from joint_quote_window import GRID_EDGE_POLICIES


# Both pool states are fixed before choosing a direction or an allocation.
# Protocol view digests use schema 1, the parent reference, graph version 1,
# hash([pool]) from the archive pool export and the pool's /43 capabilities.
VIEW = '0759510fc919643608a73dd286eb4ff07857e0567851474a3bd609ea107eed9a'
WETH = '0x4200000000000000000000000000000000000006'
POOLS = {
    '0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59': (
        'aerodrome-slipstream-context', 'aerodrome-slipstream/f8717faa-module-1',
        'f51109424fc079390783f57d9523c87500ab23a62a8e98225fa510f4834572b6'),
    '0xd0b53d9277642d899df5c87a3966a349a798f224': (
        'uniswap-v3', 'uniswap-v3/core-1',
        '48ce8997d08b22b14b0009024c6d116bd15aec7005fff671ceb7cedf20c3dbed'),
}


def _base_routes(req, q, out, bits):
    routes = q['routes']
    _require(isinstance(routes, list) and 1 <= len(routes) <= len(POOLS), 'Base route count')
    tokens = [req['sellToken'], req['buyToken']]
    steps, protocols, pools, settlements, views = [], [], [], [], {}
    sold = bought = 0
    for index, route in enumerate(routes):
        path = route if out else route['path']
        edge, = path['edges']
        pool = edge['pool_id']
        protocol, adapter, view = POOLS[pool]
        _require(pool not in pools and edge['protocol'] == protocol and path['tokens'] == tokens
                 and edge['to'] == tokens[1] and edge.get('from_token', tokens[0]) == tokens[0]
                 and edge['zero_for_one'] is (tokens[0] < tokens[1]), 'Base route order')
        pools.append(pool)
        protocols.append(protocol)
        views[f'{protocol}@{adapter}'] = view
        steps.append(dict(routeIndex=index, hopIndex=0, poolId=pool, protocol=protocol,
                          adapterVersion=adapter, protocolViewId=view))
        dx, dy = route['amount_in'], route['amount_out']
        sold += _amount(dx, bits)
        bought += _amount(dy, bits)
        _require(path['amount_in'] == dx and path['amount_out'] == dy, 'Base leg amounts')
        if out:
            _require(path['amounts'] == [dx, dy], 'Base ExactOut trace')
            hop = dict(poolId=pool, tokenIn=tokens[0], tokenOut=tokens[1], amountIn=dx,
                       amountDelivered=dy, inputUnit='token-atom', outputUnit='token-atom')
            settlements.append(dict(routeIndex=index, targetOutput=dy, outputSurplus='0', hops=[hop]))
        elif len(routes) > 1:
            settlements.append(dict(routeIndex=index, tokens=tokens, amounts=[dx, dy],
                                    amountUnits=['token-atom', 'token-atom']))
    _require(q['protocolViewIds'] == views and q['consumedIn'] == str(sold)
             and q['grossBuyAmount'] == str(bought), 'Base views or totals')
    digest = None
    if settlements:
        domain = 'exact-out-route-settlement/v1' if out else 'exact-in-route-settlement/v1'
        digest = _hash([domain, q['planHash'], settlements])
        _require(_hash(q['routeSettlements']) == _hash(settlements) and q['routeSettlementHash'] == digest,
                 'Base ordered settlement')
    else:
        _require('routeSettlements' not in q and 'routeSettlementHash' not in q, 'unexpected settlement')
    return steps, protocols, pools, digest


def _outside_grid(total, parts, amounts):
    # Boundaries are cumulative floors. An individual leg need not equal a boundary.
    after = 0
    outside = False
    for amount in amounts:
        after += amount
        index = (after * parts + total - 1) // total
        if total * index // parts != after:
            outside = True
    _require(after == total, 'Base allocation total')
    return outside


def verify_base_budget(row):
    req, q = row['request'], row['response']
    quality, limits = q['quality'], q['searchPolicyLimits']
    search = quality['allocationSearch']
    cap = limits['maxAllocationEvaluations']
    limited = cap == 12
    _require(type(cap) is int and cap in (12, 1000)
             and type(search['maxEvaluations']) is int and search['maxEvaluations'] == cap
             and type(search['evaluations']) is int and 0 < search['evaluations'] <= cap
             and search['budgetExhausted'] is limited and quality['budgetExhausted'] is limited
             and quality['budgetReasons'] == (['ALLOCATION_LIMIT'] if limited else [])
             and (not limited or search['evaluations'] == cap), 'Base allocation budget')
    if limits['policyVersion'] in GRID_EDGE_POLICIES or 'allocationLimitHit' in search:
        _require(search.get('allocationLimitHit') is limited, 'Base allocation budget limit')
    _require(search.get('refinementDeadlineHit') is False
             and search.get('exhaustiveWithinGrid') is (not limited), 'Base grid coverage')
    out = req['kind'] == 'EXACT_OUT'
    if limits['policyVersion'] in GRID_EDGE_POLICIES:
        if limited:
            # Fixed grid-edge snapshot and 12 evaluations. Only WETH ExactOut leaves three proposals.
            pending = 3 if out and req['sellToken'] == WETH else 2
            _require(type(search.get('offGridPending')) is int and search['offGridPending'] == pending,
                     'Base offGridPending count')
        else:
            _require('offGridPending' not in search, 'Base unexpected offGridPending')
    total = _amount(req['buyAmount' if out else 'sellAmount'], 256)
    parts = 20
    scope = quality['retainedAllocationScope']
    deferred = scope.get('deferredPathCount', 0)
    ordinary_paths = scope['pathCount'] - deferred
    # Two single routes plus both orders at each interior boundary.
    count = 2 + 2 * (parts - 1)
    _require(total >= parts and limits['splitParts'] == search['splitParts'] == parts
             and type(deferred) is int and 0 <= deferred < scope['pathCount']
             and ordinary_paths == scope['maxSplits'] == search['maxSplits'] == 2
             and scope['maxEvaluations'] == cap and scope['gridParts'] == search['gridParts'] == parts
             and scope['rounding'] == 'CUMULATIVE_FLOOR_ATOMIC_UNITS'
             and scope['gridPlanCountExact'] is search['gridPlanCountExact'] is (count <= cap)
             and scope['gridPlanCountLowerBound'] == search['gridPlanCountLowerBound'] == min(count, cap + 1),
             'Base grid parts or coverage')
    outside = _outside_grid(total, parts, (_amount(r['amount_out' if out else 'amount_in'], 256)
                                           for r in q['routes']))
    off = search.get('offGridEvaluations', 0)
    refinement = search['gridRefinementEvaluations']
    _require(type(off) is int and off >= 0 and type(refinement) is int and refinement >= 0
             and search['singleRouteEvaluations'] == 2 and search['unattemptedSingleRoutes'] == 0
             and search['evaluations'] == 2 + refinement + off and (limited or refinement + 2 == count),
             'Base allocation evaluation counts')
    if off:
        _require(search.get('selectedOutsideGrid') is outside, 'Base selectedOutsideGrid')
    else:
        _require(not outside and 'selectedOutsideGrid' not in search and 'offGridEvaluations' not in search,
                 'Base unexpected off-grid selection')


def verify_base_commitment(row):
    """Validate one addressed order. The VM verifier also checks the fixed requests and pool state."""
    try:
        req, q = row['request'], row['response']
        _require(req['chainKey'] == 'evm:8453' and q['quoteViewId'] == VIEW and q['graphVersion'] == 1,
                 'Base fixed view')
        verify_base_budget(row)
        cap = q['searchPolicyLimits']['maxAllocationEvaluations']
        _verify(req, q, row['plan'], 'base_limited' if cap == 12 else 'base_split', _base_routes)
    except (KeyError, IndexError, TypeError, AttributeError) as exc:
        raise ValueError(f'Base commitment: invalid field {exc}') from exc
