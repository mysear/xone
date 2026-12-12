#!/usr/bin/env python3
"""Check the slot-296 local Bank grid using independent native protocol math."""
import argparse
import json
from pathlib import Path
import subprocess
import sys

from bank_grid_oracle import Oracle
from grid_parity import INVALID, digest, read, require


# Canonical snapshot and request inventory. The latter includes the source of
# each request template (possibly a later slot), never the Router amounts.
SNAPSHOT = '1ef77e74344d364618ac16ea13abbafc42880b55cda12070ed0d93038965c6e4'
REQUESTS = '2533a078d806580a031fa1ae0cb54172230bf3a03b3ac63f7f79066bdc57c7ec'
QUOTE_VIEW = 'd3e8d53e9bbda727aeb51c5cdc5b4022f1b7f61cb263bdd61547d2d33589d5f3'
VIEWS = {
    'orca-whirlpools-static': '195de8146b44fabf8024a470fdf480fc030b485e203dadfdc6a3f1d0289121c2',
    'raydium-cpmm-creator': 'ad9a830a07abdc11c778c43a86ad99c8fefc062a84aaaecb76a113474c7ddcd7',
    'raydium-clmm-static': '25e4f20122a0c7655b0b1f3384f40ec2f91960cda5e9a734b9323806179b79fb',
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
    templates = [[r['request'], r.get('request_source_ref'), r['reference_kind']] for r in rows]
    require(canonical(sorted(templates, key=canonical)) == REQUESTS,
            'missing, duplicate or altered fixed request')


def bind(row, snapshot, pools):
    req, q = row['request'], row['response']
    require(row['http_status'] == 200 and 'error' not in q and 'error' not in row
            and canonical(q['snapshotRef']) == canonical(snapshot['reference'])
            and q['quoteViewId'] == QUOTE_VIEW and q['estimateOnly'] is True
            and q['verification']['success'] is False, 'wrong HTTP response, Bank or view')
    require(all(q[k] == req[k] for k in ('chainKey', 'kind', 'sellToken', 'buyToken')),
            'request mismatch')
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
        views[pool['protocol'] + '@' + pool['adapter_version']] = VIEWS[pool['protocol']]
    require(q['protocolViewIds'] == views, 'protocol view mismatch')
    return route, path


def amounts(req, q, route, path):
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
        require(q['requiredSellAmount'] == sold and q['inputBudget'] == q['maxSellAmount'] == budget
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


def compare(row, snapshot, pools, oracle, case):
    route, path = bind(row, snapshot, pools)
    req, edges = row['request'], path['edges']
    actual = amounts(req, row['response'], route, path)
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


def evaluate(bank, snapshot_path):
    errors, cases = [], []
    report = dict(scope='SOLANA_LOCALNET_NATIVE_MATH', production=False, freshness_claimed=False,
                  sbf_executed=False, rows=cases, errors=errors, matched_rows=0, matched_hops=0)
    try:
        grid, report['grid_sha256'] = read(bank)
        snapshot, report['snapshot_sha256'] = read(snapshot_path)
        validate_grid(grid, snapshot)
        pools = {p['pool_id']: p for p in snapshot['pools']}
        oracle = Oracle()
        report.update(snapshot_ref=snapshot['reference'], evidence=oracle.evidence)
        for index, row in enumerate(grid['rows']):
            case = dict(index=index)
            cases.append(case)
            try:
                compare(row, snapshot, pools, oracle, case)
                report['matched_rows'] += 1
                report['matched_hops'] += len(case['hops'])
            except FAILURES as exc:
                case['error'] = str(exc)
                errors.append(f'{index}: {exc}')
    except FAILURES as exc:
        errors.append(str(exc))
    if (report['matched_rows'], report['matched_hops']) != (16, 20):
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
    print(json.dumps({k: result[k] for k in ('scope', 'matched_rows', 'matched_hops', 'errors')}))
    return int(bool(result['errors']))


if __name__ == '__main__':
    sys.exit(main())
