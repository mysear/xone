#!/usr/bin/env python3
"""Check the slot-296 local Bank grid using independent native protocol math."""
import argparse
import json
from pathlib import Path
import subprocess
import sys

from bank_grid_oracle import Oracle
from grid_commitment import FixedReplayPolicy, verify_grid_commitment
from grid_parity import INVALID, digest, read, require
from quote_window_coverage import QUOTE_DIRECTIONS


# Canonical snapshot and request inventory. The latter includes the source of
# each request template (possibly a later slot), never the Router amounts.
SNAPSHOT = '1ef77e74344d364618ac16ea13abbafc42880b55cda12070ed0d93038965c6e4'
REQUESTS = '2533a078d806580a031fa1ae0cb54172230bf3a03b3ac63f7f79066bdc57c7ec'
QUOTE_VIEW = 'd3e8d53e9bbda727aeb51c5cdc5b4022f1b7f61cb263bdd61547d2d33589d5f3'
CALLER = '9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso'
RECIPIENT = '4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE'
VIEWS_40 = {
    'orca-whirlpools-static': '195de8146b44fabf8024a470fdf480fc030b485e203dadfdc6a3f1d0289121c2',
    'raydium-cpmm-creator': 'ad9a830a07abdc11c778c43a86ad99c8fefc062a84aaaecb76a113474c7ddcd7',
    'raydium-clmm-static': '25e4f20122a0c7655b0b1f3384f40ec2f91960cda5e9a734b9323806179b79fb',
}
VIEWS_41 = {
    'orca-whirlpools-static': '45e6cd3418c47b4c4e0f8214daa0a6c48437b28c8b8f2da3e1d84e52c3c0e078',
    'raydium-cpmm-creator': '578caec325da71eb6cbbedd444e7a82e0a3a2ac91b7437f8cf1c99c4515041c3',
    'raydium-clmm-static': '9bc0e6820d2c53afae23723850a5e5e20d4612a3f3bf26f7964107b85cff47f4',
}
# Recomputed from the pinned snapshot using protocol_view::partition's
# canonical hash inputs, graph version 1 and the three v42 SPL capabilities.
VIEWS_42 = {
    'orca-whirlpools-static': 'f47301e98013f5c06c8582daa651beaf7060bfe4cdf3e6db457c3fcbe81c99e0',
    'raydium-cpmm-creator': 'de787f96279458886cd14c1f03e66b7f6dfef56ee9eab615efff8f780096fcfd',
    'raydium-clmm-static': 'e9f8a8c8f025831d16291e4497e0786b7aa9cfec4f889f5582f2fb77d5ab8b25',
}
# v43 adds an empty exactOutCombinations array to all three SPL models.
# bank_grid_test reconstructs these commitments without using quote outputs.
VIEWS_43 = {
    'orca-whirlpools-static': '8eefad4947b56619c71d9c1024bed54426d46e4fc987bfdcd0818370c33af460',
    'raydium-cpmm-creator': '379def8109fa54c34455d469bf1ab4019415d104e530fc250ef1cb352a3581e4',
    'raydium-clmm-static': '13d031ebbd4835fd2d13f748c70272be4384650c29d0e88c3fb25d5df71b7604',
}
GENERATIONS = {43: VIEWS_43, 42: VIEWS_42, 41: VIEWS_41, 40: VIEWS_40}
# The fixed /43 addressed routes are order-independent across requests. Pin
# each complete route to its own request to reject rehashed extra metadata
# without discarding independently verified cells in a partial report.
PLAN_ROUTES = {
    'a2b995c97180981b2baccf6afa9f02d6e49237c597f37e45ac5dc25002b57f6e',
    '1d3781a6c7fcff9a06a5c29af26d8bbf12e71d7d00ae25d8eb674ca2eba2ead3',
    '148e7b6b8b6a497dbc18f80bbab2a4308767793a0286291a2b641738ebdff663',
    'b4d991cdf6a9dfab2217cf2cb9448c83df26bd05c2aeb6be16ab3fe105ae9988',
    '694015aacb93aa77f69b08379472983fc8a7b4e0459f05b2828c96f71356ff66',
    'd1b2c9178ddc444514bd9f4af8e43ce853044f8237c6249dd82ce40564ff86e9',
    '3ea122249e2e3f54e77d9bcf336067ba22db9cf725703da62237b5af0c4ed960',
    'b796e90ae4b49fae384c4a05f1e9fec1b1f50a1e32d4588aa043a4d7d0c2020d',
    '564695f43e83b4b3599a0b30da5d8ea00203a0dff53c1a5ef82dac2a460a258e',
    'b2f35361441e491cc8e230162f97c1596f2d760898f0c8a44c77d5a3e2b2889b',
    '687b727fe476cd340e53844742432ae8ec8ad03ccb1af48ad2500f7eea5f9470',
    'b1a1c92b842d0e16e3676aa1965779f70264f35cb83962e1cf4da077f1303904',
    '69b76ece07e4b18d2cf52a09f8d3ec2b24927c5e5d1d473ff6cd201f64e9c470',
    'd2048bb590cd9b6b560b753152fd0dd009204490e10d5e201a05182697c886d3',
    '74ec70661b579a61cbb175b518d38df3d9e4f0b3cc5c13667a7c3387c4338f8b',
    '74d853aea164e45fc5af6e9edb0b5726a7db747c65a407080f6843c53010aae3',
}
FAILURES = INVALID + (subprocess.SubprocessError, RuntimeError)


def canonical(value):
    return digest(json.dumps(value, sort_keys=True, separators=(',', ':')).encode())


def validate_grid(grid, snapshot):
    require(canonical(snapshot) == SNAPSHOT, 'not the fixed local Bank snapshot')
    rows = grid['rows']
    require(grid['source'] == 'SOLANA_LOCALNET_RESTARTED_BANK' and grid['errors'] == []
            and grid['production'] is False and grid['offline'] is True
            and grid['freshness_claimed'] is False and grid['single_pool_cells'] == 12
            and grid['mixed_routes'] == 4 and isinstance(rows, list)
            and len(rows) == grid['expected_requests'] == 16, 'invalid local Bank grid')
    plans = grid.get('plan_replay', False)
    require(type(plans) is bool and grid.get('execution_plan_rows', 0) == (16 if plans else 0),
            'invalid plan inventory')
    templates = []
    for row in rows:
        req = row['request'].copy()
        if plans:
            require(isinstance(row.get('execution_plan'), dict)
                    and req.pop('caller', None) == CALLER
                    and req.pop('recipient', None) == RECIPIENT, 'missing plan or wrong test identity')
        else:
            require('execution_plan' not in row and 'planHash' not in row['response']
                    and 'quoteId' not in row['response'], 'unexpected plan in estimate grid')
        templates.append([req, row.get('request_source_ref'), row['reference_kind']])
    require(canonical(sorted(templates, key=canonical)) == REQUESTS,
            'missing, duplicate or altered fixed request')
    if plans:
        require(len({row['response']['economicPolicyHash'] for row in rows}) == 1,
                'mixed Bank economic policies')
    # Protocol view commitments include the capability version. Select one
    # complete generation for the whole run, never a per-protocol fallback.
    observed = {view for row in rows for view in row['response']['protocolViewIds'].values()}
    for version, views in GENERATIONS.items():
        if observed == set(views.values()):
            return version, views
    raise ValueError('mixed or unknown protocol view generation')


def bind_plan(req, q, plan):
    ctx, alloc = plan['context'], plan['allocation']
    expected = dict(chain_key=req['chainKey'], caller=req['caller'], recipient=req['recipient'],
                    sell_token=req['sellToken'], buy_token=req['buyToken'],
                    slippage_bps=req['slippageBps'], deadline_ms=q['validity']['expiresAtMs'])
    require(canonical(ctx) == canonical(expected)
            and canonical(plan['snapshot']) == canonical(q['snapshotRef'])
            and plan['economic_policy_hash'] == q['economicPolicyHash']
            and plan['min_buy_amount'] == q['minBuyAmount']
            and canonical(alloc['routes']) == canonical(q['routes']), 'plan binding mismatch')
    if req['kind'] == 'EXACT_IN':
        require(alloc['sell_amount'] == q['sellAmount'] and alloc['refund'] == q['refund']
                and alloc['gross_buy_amount'] == q['grossBuyAmount'], 'plan input mismatch')
    else:
        require(plan['engine'] == q['engineVersion'] == 'xone-router-exact-out/0.1'
                and alloc['required_input'] == q['requiredSellAmount'] == q['consumedIn']
                and alloc['target_output'] == q['buyAmount']
                and alloc.get('gross_buy_amount', alloc['target_output']) == q['grossBuyAmount']
                and alloc['input_budget'] == q['inputBudget']
                and alloc['unused_input_budget'] == q['unusedInputBudget']
                and plan['max_sell_amount'] == q['maxSellAmount'], 'plan target or budget mismatch')
    # Both ordered plan formats commit the complete object except plan_hash.
    commitment = {k: v for k, v in plan.items() if k != 'plan_hash'}
    require(canonical(commitment) == plan['plan_hash'] == q['planHash'], 'plan hash mismatch')


def bind(row, snapshot, pools, generation):
    req, q = row['request'], row['response']
    require(row['http_status'] == 200 and 'error' not in q and 'error' not in row
            and canonical(q['snapshotRef']) == canonical(snapshot['reference'])
            and q['quoteViewId'] == QUOTE_VIEW
            and q['verification']['success'] is False, 'wrong HTTP response, Bank or view')
    require(all(q[k] == req[k] for k in ('chainKey', 'kind')), 'request mismatch')
    if 'execution_plan' in row:
        require(q.get('estimateOnly', False) is False and q.get('quoteId')
                and all(q.get(k, req[k]) == req[k] for k in ('sellToken', 'buyToken')),
                'expected addressed quote')
    else:
        require(q['estimateOnly'] is True and q['sellToken'] == req['sellToken']
                and q['buyToken'] == req['buyToken'], 'expected estimate')
    route, = q['routes']
    path = route if req['kind'] == 'EXACT_OUT' else route['path']
    tokens, edges = path['tokens'], path['edges']
    require(isinstance(edges, list) and len(edges) == req['constraints']['maxHops']
            and isinstance(tokens, list) and len(tokens) == len(edges) + 1
            and (tokens[0], tokens[-1]) == (req['sellToken'], req['buyToken']),
            'unexpected route')
    views = {}
    for i, edge in enumerate(edges):
        pool, zero = pools[edge['pool_id']], edge['zero_for_one']
        pair = [pool['token0'], pool['token1']]
        require(type(zero) is bool and edge['protocol'] == pool['protocol']
                and tokens[i:i+2] == (pair if zero else pair[::-1])
                and edge['to'] == tokens[i+1] and edge.get('from_token', tokens[i]) == tokens[i],
                'pool, tokens or direction mismatch')
        views[pool['protocol'] + '@' + pool['adapter_version']] = generation[pool['protocol']]
    require(q['protocolViewIds'] == views, 'protocol view mismatch')
    return route, path


def amounts(req, q, route, path, *, planned):
    tokens, edges = path['tokens'], path['edges']
    sold, bought = path['amount_in'], path['amount_out']
    require((route['amount_in'], route['amount_out']) == (sold, bought)
            and q['grossBuyAmount'] == bought and q['refund'] == '0', 'route totals mismatch')
    if req['kind'] == 'EXACT_IN':
        require(req['sellAmount'] == q['sellAmount'] == q['consumedIn'] == sold,
                'input mismatch')
        if len(edges) == 1:
            require('routeSettlements' not in q, 'unexpected single-pool settlement')
            return [sold, bought]
        settlement, = q['routeSettlements']
        values = settlement['amounts']
        expected = dict(tokens=tokens, amounts=values, amountUnits=['token-atom'] * len(tokens),
                        routeIndex=0)
    else:
        values = path['amounts']
        budget = req['maxSellAmount']
        # Addressed plans cap spend at the slippage-adjusted required input.
        # Unused budget is still calculated against the original user limit.
        maximum = budget
        if planned:
            cap = (int(sold) * (10000 + req['slippageBps']) + 9999) // 10000
            maximum = str(min(int(budget), cap))
        require(q['requiredSellAmount'] == sold and q['inputBudget'] == budget
                and q['maxSellAmount'] == maximum
                and int(sold) <= int(budget) and q['unusedInputBudget'] == str(int(budget) - int(sold))
                and req['buyAmount'] == q['minBuyAmount'] == q['buyAmount'] == bought
                and q['outputSurplus'] == '0' and q['intermediateSurplus'] == {},
                'target or budget mismatch')
        settlement, = q['routeSettlements']
        hops = []
        for i, edge in enumerate(edges):
            hop = dict(poolId=edge['pool_id'], tokenIn=tokens[i], tokenOut=tokens[i+1],
                       amountIn=values[i], amountDelivered=values[i+1],
                       inputUnit='token-atom', outputUnit='token-atom')
            if i + 1 < len(edges):
                hop.update(nextHopInput=values[i+1], intermediateSurplus='0')
            hops.append(hop)
        expected = dict(hops=hops, routeIndex=0, targetOutput=bought, outputSurplus='0')
    require(isinstance(values, list) and len(values) == len(tokens)
            and (values[0], values[-1]) == (sold, bought)
            and canonical(settlement) == canonical(expected), 'settlement mismatch')
    return values


def compare(row, snapshot, pools, oracle, case, generation):
    route, path = bind(row, snapshot, pools, generation)
    req, edges = row['request'], path['edges']
    actual = amounts(req, row['response'], route, path, planned='execution_plan' in row)
    if 'execution_plan' in row:
        bind_plan(req, row['response'], row['execution_plan'])
        case['plan_hash'] = row['execution_plan']['plan_hash']
        if req['kind'] == 'EXACT_IN':
            minimum = int(actual[-1]) * (10000 - req['slippageBps']) // 10000
            require(row['response']['minBuyAmount'] == str(minimum), 'wrong slippage minimum')
        verify_grid_commitment(req, row['response'], row['execution_plan'])
        q = row['response']
        policy = FixedReplayPolicy().route_pin(q)
        require(canonical([req, q['routes'], q['protocolViewIds'], policy, q['graphVersion']])
                in PLAN_ROUTES, 'fixed Bank route or protocol view changed')
        case['execution_binding_hash'] = row['response']['executionBindingHash']
    exact_out = req['kind'] == 'EXACT_OUT'
    # Drive each subsequent call from the independent result. Never use the
    # intermediate Router leg as an input to the reference.
    specified = req['buyAmount' if exact_out else 'sellAmount']
    hops = [None] * len(edges)
    case.update(kind=req['kind'], tokens=path['tokens'], amounts=actual, hops=hops)
    for i in (reversed(range(len(edges))) if exact_out else range(len(edges))):
        edge = edges[i]
        proof = oracle.quote(pools[edge['pool_id']], edge['zero_for_one'], int(specified), exact_out)
        require(proof['amount_out' if exact_out else 'amount_in'] == specified,
                'native specified amount mismatch')
        specified = proof['amount_in' if exact_out else 'amount_out']
        hops[i] = dict(edge=edge, proof=proof)
    reference = [hops[0]['proof']['amount_in']] + [h['proof']['amount_out'] for h in hops]
    case.update(reference=reference, deltas=[str(int(a) - int(b)) for a, b in zip(actual, reference)])
    require(actual == reference, 'native amount mismatch')


def inventory(cases, pools):
    """Index only matched direct swaps, never individual legs of mixed routes."""
    cells, mixed = {}, []
    for case in cases:
        if 'error' in case:
            continue
        hops = case['hops']
        if len(hops) == 2:
            require(hops[0]['edge']['protocol'] != hops[1]['edge']['protocol'],
                    'expected a cross-protocol route')
            mixed.append(case['index'])
            continue
        hop, = hops
        edge = hop['edge']
        key = (edge['protocol'], edge['pool_id'], case['kind'], edge['zero_for_one'])
        require(key not in cells, f'duplicate local Bank cell {key}')
        cells[key] = dict(protocol=key[0], pool_id=key[1], kind=key[2], zero_for_one=key[3],
                          row_index=case['index'], amounts=case['amounts'],
                          reference=case['reference'], deltas=case['deltas'])
    expected = [(pool['protocol'], pool['pool_id'], kind, zero)
                for pool in sorted(pools.values(), key=lambda p: p['protocol'])
                for kind, zero in QUOTE_DIRECTIONS]
    require(cells.keys() <= set(expected), 'unexpected local Bank cell')
    return [cells[key] for key in expected if key in cells], mixed


def evaluate(bank, snapshot_path):
    errors, cases = [], []
    report = dict(scope='SOLANA_LOCALNET_NATIVE_MATH', production=False, freshness_claimed=False,
                  sbf_executed=False, rows=cases, errors=errors, matched_rows=0, matched_hops=0,
                  matched_cells=0, single_pool_cells=[], mixed_route_indices=[])
    try:
        grid, report['grid_sha256'] = read(bank)
        snapshot, report['snapshot_sha256'] = read(snapshot_path)
        version, generation = validate_grid(grid, snapshot)
        report['capabilities_version'] = f'xone-protocol-capabilities/{version}'
        report['plan_replay'] = grid.get('plan_replay', False)
        pools = {p['pool_id']: p for p in snapshot['pools']}
        oracle = Oracle()
        report.update(snapshot_ref=snapshot['reference'], evidence=oracle.evidence)
        for index, row in enumerate(grid['rows']):
            case = dict(index=index)
            cases.append(case)
            try:
                compare(row, snapshot, pools, oracle, case, generation)
                report['matched_rows'] += 1
                report['matched_hops'] += len(case['hops'])
            except FAILURES as exc:
                case['error'] = str(exc)
                errors.append(f'{index}: {exc}')
        cells, mixed = inventory(cases, pools)
        report.update(matched_cells=len(cells), single_pool_cells=cells, mixed_route_indices=mixed)
    except FAILURES as exc:
        errors.append(str(exc))
    if (report['matched_rows'], report['matched_hops'], report['matched_cells'],
            len(report['mixed_route_indices'])) != (16, 20, 12, 4):
        errors.append('incomplete local Bank grid')
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ('bank', 'snapshot', 'output'):
        parser.add_argument(key, type=Path)
    args = parser.parse_args()
    with args.output.open('x') as stream:
        result = evaluate(args.bank, args.snapshot)
        json.dump(result, stream, indent=2)
        stream.write('\n')
    print(json.dumps({k: result[k] for k in ('scope', 'matched_rows', 'matched_hops',
                                             'matched_cells', 'errors')}))
    return int(bool(result['errors']))


if __name__ == '__main__':
    sys.exit(main())
