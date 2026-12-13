#!/usr/bin/env python3
"""Bind Rust Base split calldata to four addressed quotes and replay both legs atomically."""
import argparse
import json
from pathlib import Path
import subprocess

from enriched_grid_test import canonical
from grid_base_split import WETH, bind_grid, jobs_for, route_id
from grid_parity import digest, read, require
from grid_v3 import write_new


def http_binding(row, key, *, adapter='xone-base-v3-split/1'):
    q, expected, result = row['response'], row['bound'], row[key]
    fees = key == 'feeBuild'
    simulated = fees or key == 'simulationBuild'
    funded = simulated or key == 'fundingBuild'
    authority = 'FIXED_BLOCK_RPC' if funded else 'QUOTE_PLAN'
    require(result['buildHash'] == canonical({k: v for k, v in result.items() if k != 'buildHash'})
            and result['binding'] == expected and result['bindingHash'] == expected['binding_hash']
            and result['transaction'] == expected['transaction']
            and result['executionAdapterVersion'] == adapter
            and result['quoteKind'] == q['kind'] and result['costsHash'] == q['executionBinding']['costsHash']
            and all(result[k] == q[k] for k in ('quoteId', 'quoteViewId', 'snapshotRef', 'planHash',
                                                 'executionBindingHash'))
            and result['routeSettlementHash'] == (None if adapter == 'xone-base-slipstream/1'
                                                  and q['kind'] == 'EXACT_IN' else q['routeSettlementHash']),
            'Base HTTP build binding')
    require(result['authority'] == authority and result['deploymentVerified'] is funded
            and result['requiresSignature'] is True
            and result['opFees']['status'] == ('ESTIMATED' if fees else 'UNKNOWN')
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
    blockers = {'INDEPENDENT_EXECUTION_REQUIRED', 'LIVE_STATE_CHECK_REQUIRED'}
    if fees:
        blockers.add('OP_FEES_UNVERIFIED')
        estimate = result['opFees']['estimate']
        l1, operator = (int(entry['result'], 16) for entry in row['oracleCalls'])
        gas = 500_000
        priority = min(5, 7 - 3)
        total = gas * (3 + priority) + l1 + operator
        native = 100_000_000 if q['kind'] == 'EXACT_OUT' else 5_000_000
        if native < total:
            blockers.add('CALLER_NATIVE_BALANCE_REQUIRED')
        require(result['opFees']['authority'] == authority and l1 > 0 and operator == 50_000_017
                and estimate['nativeBalanceCoversEstimate'] is (native >= total)
                and estimate == dict(unsignedTransaction=estimate['unsignedTransaction'],
                                     nonce='9', gasLimit='600000', maxFeePerGas='7', maxPriorityFeePerGas='5',
                                     gasUnits=str(gas), baseFeePerGas='3', priorityFeePerGas=str(priority),
                                     baseFee=str(gas * 3), priorityFee=str(gas * priority),
                                     l1DataFee=str(l1), operatorFee=str(operator), totalFee=str(total),
                                     nativeBalance=str(native), nativeBalanceCoversEstimate=native >= total),
                'Base oracle fee estimate mismatch')
    else:
        blockers.add('OP_FEES_UNKNOWN')
    if not funded:
        blockers.update(('DEPLOYMENT_UNVERIFIED', 'CALLER_BALANCE_REQUIRED'))
    if not approved:
        blockers.add('CALLER_ALLOWANCE_REQUIRED')
    require(isinstance(result['blockers'], list) and set(result['blockers']) == blockers,
            'Base HTTP execution blockers')
    if simulated:
        block = q['snapshotRef']['block']
        sim = result['baseSimulation']
        # Gas usage is synthetic. The VM checks the actual token flows.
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
            require({'build', 'fundingBuild', 'simulationBuild', 'feeBuild', 'oracleCalls'} <= row.keys(),
                    'Base HTTP evidence required')
        bound = http_binding(row, 'build') if 'build' in row else row['bound']
        if 'fundingBuild' in row:
            require('build' in row and http_binding(row, 'fundingBuild') == bound,
                    'Base funding check changed transaction')
        if 'simulationBuild' in row:
            require('build' in row and http_binding(row, 'simulationBuild') == bound,
                    'Base simulation changed transaction')
        if 'feeBuild' in row:
            require('simulationBuild' in row and http_binding(row, 'feeBuild') == bound
                    and row['feeBuild']['baseSimulation'] == row['simulationBuild']['baseSimulation'],
                    'Base fee check changed simulation or transaction')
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
        if 'feeBuild' in row:
            calls[-1].update(oracleCalls=row['oracleCalls'],
                             unsignedTransaction=row['feeBuild']['opFees']['estimate']['unsignedTransaction'])
    job = dict(accounts=[a for j in jobs for a in j['accounts']], pools=list(states), calls=calls,
               tokens=jobs[0]['tokens'], origin=req['caller'], recipient=req['recipient'],
               block=quote['snapshotRef']['block'])
    return job, runtimes, list(bindings.values())


def export_image(path, grid_sha256, job, image, result):
    # Ganache defaults absent slots to zero. REVM also reads a slot's original
    # value on first SSTORE, even when there was no preceding SLOAD.
    known = set()
    hashes = {}
    models = {*job['tokens'], result['executor']['target']}
    for account in job['accounts']:
        address = account['address'].lower()
        if address in models or account['code'] == '0x':
            continue
        hashes[address] = digest(bytes.fromhex(account['code'][2:]))
        known.update(f'{address}:0x{int(key, 16):064x}' for key, _ in account['storage'])
    require(hashes == image['runtime_sha256']
            and digest(bytes.fromhex(image['executor_runtime'][2:])) == result['executor']['code_sha256']
            and digest(bytes.fromhex(image['ledger_runtime'][2:])) == result['ledger_sha256'],
            'Base runtime commitment mismatch')
    accumulator = '0xd0b53d9277642d899df5c87a3966a349a798f224:0x' + format(2, '064x')
    for call, row in zip(job['calls'], result['rows'], strict=True):
        missing = set(row['storage_reads']) - known
        require(missing == set(row['zero_initialized_fee_growth'])
                and missing <= (set() if call['zero'] else {accumulator}),
                f'Unproven Base SLOAD: {sorted(missing)}')
        missing_writes = set(row['storage_writes']) - known - missing
        require(not missing_writes, f'Unproven Base SSTORE: {sorted(missing_writes)}')
    payload = dict(image, grid_sha256=grid_sha256, job=job, ganache=result)
    write_new(path, (json.dumps(payload, indent=2) + '\n').encode())


def verify(grid, archive, *, require_http=False, revm_input=None, grid_sha256=None):
    job, runtimes, proofs = archive_job(grid, archive, require_http=require_http or revm_input is not None)
    command = ['node', Path(__file__).with_suffix('.cjs')]
    if revm_input is not None:
        require(grid_sha256, 'Base REVM export needs the original grid digest')
        command.append('--revm-input')
    replay = subprocess.run(command, input=json.dumps(job),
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
        if 'feeBuild' in source:
            row.update(mock_fee_build_hash=source['feeBuild']['buildHash'],
                       oracle_fee_estimate=source['feeBuild']['opFees']['estimate'])
    result.update(scope='BASE_ARCHIVED_ATOMIC_SPLIT', block=job['block'], pool_sources=proofs,
                  synthetic_erc20=True, executor_deployed_on_chain=False, production=False,
                  transactions_submitted=False, passed=True)
    if grid_sha256 is not None:
        result['grid_sha256'] = grid_sha256
    if revm_input is not None:
        export_image(revm_input, grid_sha256, job, result.pop('image'), result)
    return result


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--require-http', action='store_true',
                        help='Require default, mock-funded, mock-simulated and oracle fee HTTP builds')
    parser.add_argument('--revm-input', type=Path,
                        help='Export the strict REVM replay inputs and Ganache reference. Implies --require-http.')
    for name in ('grid', 'archive', 'output'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    data, grid_sha256 = read(args.grid)
    payload = verify(data, args.archive, require_http=args.require_http,
                     revm_input=args.revm_input, grid_sha256=grid_sha256)
    write_new(args.output, (json.dumps(payload, indent=2) + '\n').encode())
    print('Verified four atomic Base splits, eight callbacks and twenty rejected calls.')
