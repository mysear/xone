#!/usr/bin/env python3
"""Replay addressed Base V3 and Slipstream allocations and full-size alternatives."""

import argparse
import json
from pathlib import Path
import subprocess

from base_split_commitment import verify_base_commitment
from enriched_grid_test import canonical
from grid_parity import PINS, digest, read, require
from grid_v3 import DEPLOYMENTS, prestate, write_new


PROFILES = {'base-aerodrome-slipstream': 'aerodrome-slipstream-context',
            'base-uniswap-v3': 'uniswap-v3'}
POLICY = 'BASE_SLIPSTREAM_ORDERED_ROUTES_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING'
WETH = '0x4200000000000000000000000000000000000006'
USDC = '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913'


def amount(value):
    n = int(value)
    require(str(n) == value and 0 < n < 2**255, 'invalid swap amount')
    return n


def bind_plan(row):
    req, q, plan = row['request'], row['response'], row['plan']
    require(req['chainKey'] == q['chainKey'] == 'evm:8453'
            and req['kind'] == q['kind'] == 'EXACT_OUT' and req['verification'] == 'FAST'
            and req['slippageBps'] == 0 and not q.get('estimateOnly') and q['quoteId'],
            'expected an addressed Base ExactOut quote')
    target, paid = amount(req['buyAmount']), amount(q['requiredSellAmount'])
    budget = int(req['maxSellAmount'])
    require(paid <= budget < 2**256 and str(budget) == req['maxSellAmount'] == q['inputBudget']
            and str(budget - paid) == q['unusedInputBudget']
            and str(paid) == q['consumedIn'] == q['maxSellAmount'] == plan['max_sell_amount']
            and str(target) == q['buyAmount'] == q['grossBuyAmount'] == q['minBuyAmount']
            == plan['min_buy_amount'] and q['outputSurplus'] == '0', 'quote totals')
    context = dict(chain_key=req['chainKey'], caller=req['caller'], recipient=req['recipient'],
                   sell_token=req['sellToken'], buy_token=req['buyToken'], slippage_bps=0,
                   deadline_ms=q['validity']['expiresAtMs'])
    allocation = dict(input_budget=q['inputBudget'], unused_input_budget=q['unusedInputBudget'],
                      required_input=str(paid), target_output=str(target), routes=q['routes'])
    expected = dict(engine=q['engineVersion'], context=context, snapshot=q['snapshotRef'],
                    allocation=allocation, min_buy_amount=str(target), max_sell_amount=str(paid),
                    economic_policy_hash=q['economicPolicyHash'])
    require(canonical(plan) == canonical(dict(expected, plan_hash=q['planHash']))
            and canonical(expected) == q['planHash'],
            'execution plan commitment')
    routes = q['routes']
    require(len(routes) == 2 and sum(amount(r['amount_in']) for r in routes) == paid
            and sum(amount(r['amount_out']) for r in routes) == target, 'split totals')
    return req, q


def bind_grid(grid):
    requests = {}
    for sell, buy, sold, bought, budget in (
        (WETH, USDC, '900000000000000000', '1500000000', '2000000000000000000'),
        (USDC, WETH, '350000000', '210000000000000000', '3000000000'),
    ):
        common = dict(chainKey='evm:8453', sellToken=sell, buyToken=buy,
                      caller='0xbbed7fdf8465ac61d5662b38af06f3a25a9b3d66',
                      recipient='0x0000000000000000000000000000000000000034',
                      slippageBps=0, verification='FAST')
        requests[sell, 'EXACT_IN'] = dict(common, kind='EXACT_IN', sellAmount=sold)
        requests[sell, 'EXACT_OUT'] = dict(common, kind='EXACT_OUT', buyAmount=bought, maxSellAmount=budget)
    bound, views, plans = [], set(), set()
    for row in grid['rows']:
        req, q = row['request'], row['response']
        expected = requests.pop((req['sellToken'], req['kind']), None)
        require(expected and canonical(req) == canonical(expected), 'unknown or duplicate Base request')
        verify_base_commitment(row)
        views.add((q['quoteViewId'], q['searchPolicyHash'], q['economicPolicyHash']))
        plans.add(q['planHash'])
        bound.append((req, q))
    require(not requests and len(views) == 1 and len(plans) == 4, 'incomplete Base split grid')
    return bound


def route_id(route):
    return route.get('path', route)['edges'][0]['pool_id']


def jobs_for(req, q, archive, *, legs_only=False, addressed=False):
    jobs, bindings, versions = [], {}, set()
    ref = q['snapshotRef']
    out = req['kind'] == 'EXACT_OUT'
    legs = {route_id(r): r for r in q['routes']}
    require(len(legs) == len(q['routes']) and 1 <= len(legs) <= 2, 'duplicated or missing leg')
    scope = []
    for entry in DEPLOYMENTS:
        if entry.name not in PROFILES:
            continue
        report, sha = read(archive / entry.name / 'report.json')
        body = report['parser_baseline']['body']
        pinned = [body['reference'], body['pools'], report['quote_request'],
                  report['original_VM_recipient_delta']]
        require(report['id'] == entry.name and report['chain'] == entry.chain
                and report['parser_baseline']['status'] == 200 and canonical(pinned) == PINS[entry.name]
                and body['reference']['block'] == ref['block'], 'fixed Base report')
        pool, = body['pools']
        pid = pool['pool_id']
        scope.append(pid)
        versions.add(pool['adapter_version'])
        context = pool.get('slipstream_context')
        core = context['core'] if context else pool['v3']
        if context:
            require(req['caller'] == context['view_origin'], 'wrong Slipstream origin')
        tokens = [pool['token0'], pool['token1']]
        route = legs.pop(pid, None)
        zero = req['sellToken'] == tokens[0]
        pair = tokens if zero else tokens[::-1]
        require(pool['chain_key'] == req['chainKey'] and pool['protocol'] == PROFILES[entry.name]
                and pair == [req['sellToken'], req['buyToken']], 'wrong Base pair')
        if route is not None:
            edge = dict(pool_id=pid, protocol=pool['protocol'], zero_for_one=zero, to=req['buyToken'])
            amounts = dict(amount_in=route['amount_in'], amount_out=route['amount_out'])
            path = dict(edges=[edge], tokens=pair, **amounts)
            if out:
                expected = dict(path, factory=core['factory'], amounts=[route['amount_in'], route['amount_out']])
                if len(q['routes']) == 2:
                    require(q['quality']['pathPolicy'][pool['protocol']] == POLICY, 'split funding policy')
            else:
                expected = dict(path=path, **amounts)
            require(canonical(route) == canonical(expected), 'split leg')
        accounts, proof = prestate(entry, ref['block'])
        factory, = (a for a in accounts if a['address'] == core['factory'])
        code_hash = digest(bytes.fromhex(factory['code'][2:]))
        require(factory['code'] != '0x' and core.get('factory_code_sha256', code_hash) == code_hash,
                'factory runtime')
        calls = []
        fixed = 'amount_out' if out else 'amount_in'
        targets = [('leg', route[fixed])] if route is not None else []
        if not legs_only:
            targets.append(('single', req['buyAmount' if out else 'sellAmount']))
        for kind, quantity in targets:
            index = len(bindings)
            amount(quantity)
            calls.append(dict(index=index, zero=zero, specified=('-' if out else '') + quantity))
            bindings[index] = dict(kind=kind, pool=pid, origin=req['caller'], **{fixed: quantity},
                                   runtime_sha256=core['code_sha256'], factory_sha256=code_hash,
                                   report_sha256=sha, archive_id=entry.name, prestate=proof)
        jobs.append(dict(pool=pid, tokens=tokens, origin=req['caller'], block=ref['block'],
                         accounts=accounts, calls=calls))
        if addressed:
            jobs[-1]['recipient'] = req['recipient']
    require(len(set(scope)) == 2 and canonical(sorted(scope)) == ref['scope_hash'] == q['scopeHash'],
            'pool scope')
    require(not legs and canonical(sorted(versions)) == ref['adapter_set_hash'], 'pool inventory')
    return jobs, bindings


def replay(req, q, archive, *, legs_only=False, addressed=False):
    jobs, bindings = jobs_for(req, q, archive, legs_only=legs_only, addressed=addressed)
    result = subprocess.run(['node', Path(__file__).with_name('grid_v3.cjs')], input=json.dumps(jobs),
                            text=True, stdout=subprocess.PIPE, check=True, timeout=600)
    rows, legs, singles = [], {}, {}
    out = req['kind'] == 'EXACT_OUT'
    fixed, objective = ('amount_out', 'amount_in') if out else ('amount_in', 'amount_out')
    for row in json.loads(result.stdout):
        binding = bindings.pop(row['index'])
        require(all(row['proof'][key] == binding[key] for key in ('pool', 'origin', 'runtime_sha256'))
                and (not addressed or row['proof']['recipient'] == req['recipient'])
                and row[fixed] == binding[fixed], 'VM call mismatch')
        costs = legs if binding['kind'] == 'leg' else singles
        costs[binding['pool']] = amount(row[objective])
        rows.append({**binding, **row})
    require(not bindings and legs == {route_id(r): amount(r[objective]) for r in q['routes']},
            'VM leg objective mismatch')
    total = sum(legs.values())
    require(str(total) == q['consumedIn' if out else 'grossBuyAmount'], 'VM total mismatch')
    payload = dict(engine='ARCHIVED_V3_POOL_EVM', plan_hash=q['planHash'], block=q['snapshotRef']['block'],
                   amount_out=q['grossBuyAmount'], amount_in=q['consumedIn'], rows=rows,
                   split_legs_verified=len(legs) == 2, single_routes_verified=False)
    if legs_only:
        # This evidence cannot establish an improvement over either full-size swap.
        return payload
    require(len(singles) == 2 and legs.keys() <= singles.keys(), 'missing single route')
    best = min(singles.values()) if out else max(singles.values())
    improvement = best - total if out else total - best
    baseline = q['quality']['singleRouteBaseline']
    require((improvement > 0 if len(legs) == 2 else improvement == 0)
            and baseline['requiredSellAmount'] == (str(best) if out else req['sellAmount'])
            and baseline['selectedRawImprovement'] == str(improvement)
            and baseline['grossBuyAmount'] == (req['buyAmount'] if out else str(best))
            and baseline['pools'] in [[key] for key, cost in singles.items() if cost == best],
            'single route comparison')
    if addressed:
        require(baseline['objective'] == ('MINIMUM_REQUIRED_SELL_AMOUNT' if out else 'MAXIMUM_GROSS_BUY_AMOUNT')
                and baseline['scope'] == 'EVALUATED_FEASIBLE_SINGLE_ROUTES_ON_QUOTE_SNAPSHOT',
                'wrong baseline objective')
        payload.update(request=req, quote_id=q['quoteId'], recipient_delta=q['grossBuyAmount'],
                       execution_binding_hash=q['executionBindingHash'])
    return dict(payload, single_routes_verified=True, best_single=str(best),
                **{'saved_input' if out else 'extra_output': str(improvement)}, passed=True)


def verify_grid(grid, archive):
    rows = [replay(req, q, archive, addressed=True) for req, q in bind_grid(grid)]
    return dict(scope='BASE_FIXED_POOL_GROSS_AMOUNTS', rows=rows, matched_cells=len(rows),
                synthetic_callback_and_tokens=True, transaction_execution_verified=False, passed=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('quote', 'archive', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--legs-only', action='store_true',
                        help='Check only the split amounts. Do not certify either full-size swap or savings.')
    args = parser.parse_args()
    row, sha = read(args.quote)
    if 'rows' in row:
        require(not args.legs_only, 'grid requires full-size alternatives')
        payload = verify_grid(row, args.archive)
        payload['quote_sha256'] = sha
        write_new(args.output, (json.dumps(payload, indent=2) + '\n').encode())
        print('Verified four Base quotes against the archived pool contracts and both full-size swaps.')
        return
    req, q = bind_plan(row)
    payload = replay(req, q, args.archive, legs_only=args.legs_only)
    payload['quote_sha256'] = sha
    write_new(args.output, (json.dumps(payload, indent=2) + '\n').encode())
    if args.legs_only:
        print('Verified both split legs only. Full-size swaps and savings remain unverified.')
    else:
        print(f"Verified both legs and full-size alternatives. Saved {payload['saved_input']} input atoms.")


if __name__ == '__main__':
    main()
