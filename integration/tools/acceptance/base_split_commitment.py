"""Reconstruct ordered Base 63180533 FAST commitments independently of pool execution."""
from grid_commitment import _amount, _hash, _require, _verify


# Both pool states are fixed before choosing a direction or an allocation.
# Protocol view digests use schema 1, the parent reference, graph version 1,
# hash([pool]) from the archive pool export and the pool's /43 capabilities.
VIEW = '0759510fc919643608a73dd286eb4ff07857e0567851474a3bd609ea107eed9a'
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


def verify_base_commitment(row):
    """Validate one addressed order. The VM verifier also checks the fixed requests and pool state."""
    try:
        req, q = row['request'], row['response']
        _require(req['chainKey'] == 'evm:8453' and q['quoteViewId'] == VIEW and q['graphVersion'] == 1,
                 'Base fixed view')
        search = q['quality']['allocationSearch']
        cap = q['searchPolicyLimits']['maxAllocationEvaluations']
        limited = cap == 12
        _require(type(cap) is int and cap in (12, 1000)
                 and type(search['maxEvaluations']) is int and search['maxEvaluations'] == cap
                 and type(search['evaluations']) is int and 0 < search['evaluations'] <= cap
                 and search['budgetExhausted'] is limited and q['quality']['budgetExhausted'] is limited
                 and q['quality']['budgetReasons'] == (['ALLOCATION_LIMIT'] if limited else [])
                 and (not limited or search['evaluations'] == cap), 'Base allocation budget')
        _verify(req, q, row['plan'], 'base_limited' if limited else 'base_split', _base_routes)
    except (KeyError, IndexError, TypeError, AttributeError) as exc:
        raise ValueError(f'Base commitment: invalid field {exc}') from exc
