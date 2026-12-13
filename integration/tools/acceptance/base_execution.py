#!/usr/bin/env python3
"""Bind Rust Base split calldata to four addressed quotes and replay both legs atomically."""
import argparse
import json
from pathlib import Path
import subprocess

from enriched_grid_test import canonical
from grid_base_split import WETH, bind_grid, jobs_for, route_id
from grid_parity import read, require
from grid_v3 import write_new


def http_binding(row, key):
    q, expected, result = row['response'], row['bound'], row[key]
    simulated = key == 'simulationBuild'
    funded = key in ('fundingBuild', 'simulationBuild')
    authority = 'FIXED_BLOCK_RPC' if funded else 'QUOTE_PLAN'
    require(result['buildHash'] == canonical({k: v for k, v in result.items() if k != 'buildHash'})
            and result['binding'] == expected and result['bindingHash'] == expected['binding_hash']
            and result['transaction'] == expected['transaction']
            and result['executionAdapterVersion'] == 'xone-base-v3-split/1'
            and result['quoteKind'] == q['kind'] and result['costsHash'] == q['executionBinding']['costsHash']
            and all(result[k] == q[k] for k in ('quoteId', 'quoteViewId', 'snapshotRef', 'planHash',
                                                 'executionBindingHash', 'routeSettlementHash')),
            'Base HTTP build binding')
    require(result['authority'] == authority and result['deploymentVerified'] is funded
            and result['requiresSignature'] is True and result['opFees']['status'] == 'UNKNOWN'
            and all(result[k] is False for k in ('ready', 'signed', 'submitted', 'verified',
                                                  'productionReady', 'independentExecutionVerified')),
            'Base HTTP execution claims')
    a, approval, balance = expected['allowance'], result['callerApproval'], result['callerBalance']
    approved = simulated or (funded and q['kind'] == 'EXACT_OUT')
    status = ('SUFFICIENT' if approved else 'APPROVAL_REQUIRED') if funded else 'UNKNOWN'
    require(all(r['authority'] == authority and r['requiredInput'] == a['amount']
                and r['token'] == a['token'] and r['owner'] == a['owner'] for r in (approval, balance))
            and approval['spender'] == a['spender'] and approval['bindingHash'] == expected['binding_hash']
            and approval['status'] == status
            and approval['observedAllowance'] == (a['amount'] if approved else '0' if funded else None)
            and approval['additionalApprovalNative'] == ('0' if approved else None)
            and balance['status'] == ('SUFFICIENT' if funded else 'UNKNOWN')
            and balance['observedBalance'] == (a['amount'] if funded else None),
            'Base HTTP funding disclosure')
    blockers = {'INDEPENDENT_EXECUTION_REQUIRED', 'OP_FEES_UNKNOWN', 'LIVE_STATE_CHECK_REQUIRED'}
    if not funded:
        blockers.update(('DEPLOYMENT_UNVERIFIED', 'CALLER_BALANCE_REQUIRED'))
    if not approved:
        blockers.add('CALLER_ALLOWANCE_REQUIRED')
    require(isinstance(result['blockers'], list) and set(result['blockers']) == blockers,
            'Base HTTP execution blockers')
    if simulated:
        block = q['snapshotRef']['block']
        sim = result['baseSimulation']
        # This RPC fixture checks the L2 component only. The VM checks the actual token flows.
        require(sim['status'] == 'SUCCEEDED' and sim['reason'] is None
                and sim['blockHash'] == block['hash']
                and sim['spent'] == q['consumedIn'] and sim['received'] == q['grossBuyAmount']
                and sim['latest']['isSnapshot'] is True and sim['latest']['hash'] == block['hash']
                and sim['latest']['number'] == block['number_or_slot']
                and sim['gasEstimate'] == dict(blockHash=block['hash'], gasUnits=500000,
                                                baseFeePerGas='3', estimatedBaseFee='1500000'),
                'Base HTTP simulated settlement, head or gas mismatch')
    else:
        require('baseSimulation' not in result, 'Base unexpected simulation claim')
    return dict(result['binding'], transaction=result['transaction'])


def archive_job(grid, archive, *, require_http=False):
    # bind_grid checks all four route settlements and their common snapshot.
    cases = bind_grid(grid)
    req, quote = cases[0]
    jobs, bindings = jobs_for(req, quote, archive, legs_only=True, addressed=True)
    states, runtimes = {}, {}
    for binding in bindings.values():
        report, sha = read(archive / binding['archive_id'] / 'report.json')
        require(sha == binding['report_sha256'], 'Base report changed')
        pool, = report['parser_baseline']['body']['pools']
        if 'v3' in pool:
            pool['v3']['factory_code_sha256'] = binding['factory_sha256']
        states[pool['pool_id']] = canonical(pool)
        runtimes[pool['pool_id']] = binding['runtime_sha256']

    calls = []
    for row, (request, q) in zip(grid['rows'], cases, strict=True):
        out = request['kind'] == 'EXACT_OUT'
        if require_http:
            require({'build', 'fundingBuild', 'simulationBuild'} <= row.keys(), 'Base HTTP evidence required')
        bound = http_binding(row, 'build') if 'build' in row else row['bound']
        if 'fundingBuild' in row:
            require('build' in row and http_binding(row, 'fundingBuild') == bound,
                    'Base funding check changed transaction')
        if 'simulationBuild' in row:
            require('build' in row and http_binding(row, 'simulationBuild') == bound,
                    'Base simulation changed transaction')
        dx, dy = q['consumedIn'], q['grossBuyAmount']
        allowance = dict(token=request['sellToken'], owner=request['caller'],
                         spender=bound['executor']['target'], amount=dx)
        require(bound['plan_hash'] == q['planHash'] and bound['pool_state_hashes'] == states
                and bound['exact_out'] is out and bound['allowance'] == allowance
                and bound['max_input'] == dx and bound['min_output'] == dy
                and canonical(['base-v3-split/1', dict(bound, binding_hash='')]) == bound['binding_hash'],
                'Base transaction binding')
        legs = [dict(pool=route_id(r), sold=r['amount_in'], bought=r['amount_out']) for r in q['routes']]
        require(len(legs) == len(states) == 2 and {leg['pool'] for leg in legs} == set(states),
                'Base ordered pools')
        calls.append(dict(exact=out, zero=request['sellToken'] == WETH, legs=legs, bound=bound,
                          budget=request['maxSellAmount'] if out else request['sellAmount'],
                          deadline=(q['validity']['expiresAtMs'] - 1) // 1000))
    job = dict(accounts=[a for j in jobs for a in j['accounts']], pools=list(states), calls=calls,
               tokens=jobs[0]['tokens'], origin=req['caller'], recipient=req['recipient'],
               block=quote['snapshotRef']['block'])
    return job, runtimes, list(bindings.values())


def verify(grid, archive, *, require_http=False):
    job, runtimes, proofs = archive_job(grid, archive, require_http=require_http)
    replay = subprocess.run(['node', Path(__file__).with_suffix('.cjs')], input=json.dumps(job),
                            stdout=subprocess.PIPE, text=True, check=True, timeout=600)
    result = json.loads(replay.stdout)
    for row, source in zip(result['rows'], grid['rows'], strict=True):
        bound, q = source['bound'], source['response']
        require(row['binding_hash'] == bound['binding_hash'] and row['call_data'] == bound['transaction']['data']
                and all(row['executed_runtime_sha256'][k] == v for k, v in runtimes.items())
                and row['spent'] == q['consumedIn'] and row['received'] == q['grossBuyAmount']
                and row['unspent'] == q.get('unusedInputBudget', '0')
                and row['allowance_before'] == bound['allowance']['amount'] and row['allowance_after'] == '0',
                'Base execution mismatch')
        row.update(quote_id=q['quoteId'], plan_hash=q['planHash'])
        if 'build' in source:
            row.update(http_build_hash=source['build']['buildHash'])
        if 'fundingBuild' in source:
            row.update(mock_funding_build_hash=source['fundingBuild']['buildHash'])
        if 'simulationBuild' in source:
            sim = source['simulationBuild']['baseSimulation']
            require(sim['spent'] == row['spent'] and sim['received'] == row['received'],
                    'Base mock RPC settlement disagrees with VM')
            row.update(mock_simulation_build_hash=source['simulationBuild']['buildHash'])
    return dict(result, scope='BASE_ARCHIVED_ATOMIC_SPLIT', block=job['block'], pool_sources=proofs,
                synthetic_erc20=True, executor_deployed_on_chain=False, production=False,
                transactions_submitted=False, passed=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--require-http', action='store_true',
                        help='Require default, mock-funded and mock-simulated HTTP builds')
    for name in ('grid', 'archive', 'output'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    data, digest = read(args.grid)
    payload = verify(data, args.archive, require_http=args.require_http)
    payload['grid_sha256'] = digest
    write_new(args.output, (json.dumps(payload, indent=2) + '\n').encode())
    print('Verified four atomic Base splits, eight callbacks and twenty rejected calls.')
