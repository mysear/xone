#!/usr/bin/env python3
"""Replay both legs and both full-size alternatives of a Base ExactOut split."""

import argparse
import json
from pathlib import Path
import subprocess

from enriched_grid_test import canonical
from grid_parity import PINS, digest, read, require
from grid_v3 import DEPLOYMENTS, prestate, write_new


PROFILES = {'base-aerodrome-slipstream': 'aerodrome-slipstream-context',
            'base-uniswap-v3': 'uniswap-v3'}
POLICY = 'BASE_SLIPSTREAM_ORDERED_ROUTES_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING'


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


def jobs_for(req, q, archive, *, legs_only=False):
    jobs, bindings, versions = [], {}, set()
    ref = q['snapshotRef']
    legs = {r['edges'][0]['pool_id']: r for r in q['routes']}
    require(len(legs) == 2 and canonical(sorted(legs)) == ref['scope_hash'] == q['scopeHash'],
            'pool scope')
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
        versions.add(pool['adapter_version'])
        context = pool.get('slipstream_context')
        core = context['core'] if context else pool['v3']
        if context:
            require(req['caller'] == context['view_origin'], 'wrong Slipstream origin')
        tokens = [pool['token0'], pool['token1']]
        route = legs.pop(pid)
        zero = req['sellToken'] == tokens[0]
        edge = dict(pool_id=pid, protocol=pool['protocol'], zero_for_one=zero, to=req['buyToken'])
        expected = dict(factory=core['factory'], edges=[edge], tokens=tokens if zero else tokens[::-1],
                        amount_in=route['amount_in'], amount_out=route['amount_out'],
                        amounts=[route['amount_in'], route['amount_out']])
        require(pool['chain_key'] == req['chainKey'] and pool['protocol'] == PROFILES[entry.name]
                and q['quality']['pathPolicy'][pool['protocol']] == POLICY
                and canonical(route) == canonical(expected)
                and route['tokens'] == [req['sellToken'], req['buyToken']], 'split leg')
        accounts, proof = prestate(entry, ref['block'])
        factory, = (a for a in accounts if a['address'] == core['factory'])
        code_hash = digest(bytes.fromhex(factory['code'][2:]))
        require(factory['code'] != '0x' and core.get('factory_code_sha256', code_hash) == code_hash,
                'factory runtime')
        calls = []
        targets = [('leg', route['amount_out'])]
        if not legs_only:
            targets.append(('single', req['buyAmount']))
        for kind, out in targets:
            index = len(bindings)
            calls.append(dict(index=index, zero=zero, specified='-' + out))
            bindings[index] = dict(kind=kind, pool=pid, origin=req['caller'], amount_out=out,
                                   runtime_sha256=core['code_sha256'], factory_sha256=code_hash,
                                   report_sha256=sha, archive_id=entry.name, prestate=proof)
        jobs.append(dict(pool=pid, tokens=tokens, origin=req['caller'], block=ref['block'],
                         accounts=accounts, calls=calls))
    require(not legs and canonical(sorted(versions)) == ref['adapter_set_hash'], 'pool inventory')
    return jobs, bindings


def replay(req, q, archive, *, legs_only=False):
    jobs, bindings = jobs_for(req, q, archive, legs_only=legs_only)
    result = subprocess.run(['node', Path(__file__).with_name('grid_v3.cjs')], input=json.dumps(jobs),
                            text=True, stdout=subprocess.PIPE, check=True, timeout=600)
    rows, legs, singles = [], {}, {}
    for row in json.loads(result.stdout):
        binding = bindings.pop(row['index'])
        require(all(row['proof'][key] == binding[key] for key in ('pool', 'origin', 'runtime_sha256'))
                and row['amount_out'] == binding['amount_out'], 'VM call mismatch')
        costs = legs if binding['kind'] == 'leg' else singles
        costs[binding['pool']] = amount(row['amount_in'])
        rows.append({**binding, **row})
    require(not bindings and legs == {r['edges'][0]['pool_id']: amount(r['amount_in']) for r in q['routes']},
            'VM leg input mismatch')
    paid = sum(legs.values())
    payload = dict(engine='ARCHIVED_V3_POOL_EVM', plan_hash=q['planHash'], block=q['snapshotRef']['block'],
                   amount_out=req['buyAmount'], amount_in=str(paid), rows=rows,
                   split_legs_verified=True, single_routes_verified=False)
    if legs_only:
        # This evidence cannot establish an improvement over either full-size swap.
        return payload
    require(singles.keys() == legs.keys(), 'missing single route')
    best = min(singles.values())
    baseline = q['quality']['singleRouteBaseline']
    require(paid < best and baseline['requiredSellAmount'] == str(best)
            and baseline['selectedRawImprovement'] == str(best - paid)
            and baseline['grossBuyAmount'] == req['buyAmount']
            and baseline['pools'] in [[key] for key, cost in singles.items() if cost == best],
            'single route comparison')
    return dict(payload, single_routes_verified=True, best_single=str(best),
                saved_input=str(best - paid), passed=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('quote', 'archive', 'output'):
        parser.add_argument(name, type=Path)
    parser.add_argument('--legs-only', action='store_true',
                        help='Check only the split amounts. Do not certify either full-size swap or savings.')
    args = parser.parse_args()
    row, sha = read(args.quote)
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
