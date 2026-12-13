#!/usr/bin/env python3
"""Verify the complete single-pool Base grid against the archived Slipstream runtime."""

import argparse
import json
from pathlib import Path
import subprocess

from base_execution import export_image, http_binding
from enriched_grid_test import canonical
from grid_commitment import _route, _verify
from grid_parity import PINS, digest, read, require
from grid_v3 import DEPLOYMENTS, prestate, write_new


def requests(pool):
    for reverse, sold, bought, budget in (
        (False, 900_000_000_000_000_000, 1_500_000_000, 2_000_000_000_000_000_000),
        (True, 350_000_000, 210_000_000_000_000_000, 3_000_000_000),
    ):
        tokens = [pool['token0'], pool['token1']]
        sell, buy = tokens[::-1] if reverse else tokens
        common = dict(chainKey='evm:8453', sellToken=sell, buyToken=buy,
                      caller=pool['slipstream_context']['view_origin'], recipient='0x' + '34'.zfill(40),
                      verification='FAST')
        for scale, bps in ((1, 0), (10, 0), (100, 0), (10, 50)):
            yield dict(common, kind='EXACT_IN', slippageBps=bps, sellAmount=str(sold // scale))
            yield dict(common, kind='EXACT_OUT', slippageBps=bps, buyAmount=str(bought // scale),
                       maxSellAmount=str(budget))


def pool_delta(before, writes, final):
    require(len(writes) == len(final) and set(writes) == set(final) and final.keys() <= before.keys(),
            'Slipstream unproven or inconsistent pool writes')
    delta = {}
    for key, value in final.items():
        require(isinstance(value, str) and value.isascii() and value.isdecimal() and len(value) <= 78
                and str(int(value)) == value and int(value) < 2**256, 'Slipstream invalid slot value')
        if value != before[key]:
            delta[key] = [before[key], value]
    require(delta, 'Slipstream empty pool delta')
    return delta


def verify(grid, archive, *, revm_input=None, grid_sha256=None):
    entry, = (e for e in DEPLOYMENTS if e.name == 'base-aerodrome-slipstream')
    report, sha = read(archive / entry.name / 'report.json')
    body = report['parser_baseline']['body']
    require(report['id'] == entry.name and report['chain'] == entry.chain
            and report['parser_baseline']['status'] == 200
            and canonical([body['reference'], body['pools'], report['quote_request'],
                           report['original_VM_recipient_delta']]) == PINS[entry.name], 'Slipstream archive')
    pool, = body['pools']
    pid = pool['pool_id']
    core = pool['slipstream_context']['core']
    block = body['reference']['block']
    accounts, proof = prestate(entry, block)
    expected = {canonical(req): req for req in requests(pool)}
    calls, views = [], set()
    for row in grid['rows']:
        req, q, bound = row['request'], row['response'], row['bound']
        require(expected.pop(canonical(req), None) == req, 'duplicate or unexpected Slipstream order')
        # The search limits match the Base split grid. The snapshot contains
        # only Slipstream and every committed path must have exactly one hop.
        _verify(req, q, row['plan'], 'base_split', _route)
        views.add((q['quoteViewId'], q['searchPolicyHash'], q['economicPolicyHash']))
        ref = q['snapshotRef']
        out = req['kind'] == 'EXACT_OUT'
        zero = req['sellToken'] == pool['token0']
        sold, bought = q['consumedIn'], q['grossBuyAmount']
        route, = q['routes']
        edge, = route.get('path', route)['edges']
        require(ref['block'] == block and ref['scope_hash'] == canonical([pid])
                and ref['adapter_set_hash'] == canonical([pool['adapter_version']])
                and edge == dict(pool_id=pid, protocol=pool['protocol'], zero_for_one=zero, to=req['buyToken'])
                and (not out or route['factory'] == core['factory']), 'wrong Slipstream route')
        maximum = q['maxSellAmount'] if out else sold
        allowance = dict(token=req['sellToken'], owner=req['caller'], spender=bound['executor']['target'],
                         amount=maximum)
        require(bound['plan_hash'] == q['planHash'] and bound['pool_state_hashes'] == {pid: canonical(pool)}
                and bound['exact_out'] is out and bound['allowance'] == allowance
                and bound['max_input'] == maximum and bound['min_output'] == q['minBuyAmount']
                and canonical(['base-slipstream/1', dict(bound, binding_hash='')]) == bound['binding_hash'],
                'Slipstream binding')
        for key in ('build', 'fundingBuild', 'simulationBuild', 'feeBuild'):
            require(http_binding(row, key, adapter='xone-base-slipstream/1') == bound,
                    'Slipstream HTTP build changed transaction')
        require(row['feeBuild']['baseSimulation'] == row['simulationBuild']['baseSimulation'],
                'Slipstream fee check changed simulation')
        calls.append(dict(exact=out, zero=zero, legs=[dict(pool=pid, sold=sold, bought=bought)], bound=bound,
                          oracleCalls=row['oracleCalls'],
                          unsignedTransaction=row['feeBuild']['opFees']['estimate']['unsignedTransaction'],
                          budget=req['maxSellAmount'] if out else req['sellAmount'],
                          deadline=(q['validity']['expiresAtMs'] - 1) // 1000))
    require(not expected and len(views) == 1, 'incomplete or mixed Slipstream grid')
    first = grid['rows'][0]['request']
    job = dict(slipstreamOnly=True, pools=[pid], accounts=accounts, block=block, calls=calls,
               tokens=[pool['token0'], pool['token1']], origin=first['caller'], recipient=first['recipient'])
    command = ['node', Path(__file__).with_name('base_execution.cjs')]
    if revm_input is not None:
        require(grid_sha256, 'Slipstream export needs the original grid digest')
        # Match JSON.stringify(job.accounts) before applying ephemeral wallet state.
        require(digest(json.dumps(accounts, separators=(',', ':')).encode()) ==
                '10a8b90a3d9a5fcb02673134cd15b30b254d7b2af872456ccf7d798920e4cf17',
                'Slipstream account image mismatch')
        # Each call starts at the same pinned state. Only the route pool may
        # change archived storage, never the implementation or fee modules.
        before = {f'{pid}:0x{int(k, 16):064x}': str(int(v, 16))
                  for account in accounts if account['address'].lower() == pid
                  for k, v in account['storage']}
        command.append('--revm-input')
    vm = subprocess.run(command, input=json.dumps(job),
                        text=True, stdout=subprocess.PIPE, check=True, timeout=600)
    result = json.loads(vm.stdout)
    for row, source in zip(result['rows'], grid['rows'], strict=True):
        bound, q = source['bound'], source['response']
        limit = ('InputLimit', 2) if bound['exact_out'] else ('OutputLimit', 5)
        require([(r['error'], r['token_writes']) for r in row['simulated_reverts']] == [('Allowance', 2), limit]
                and all(r['revert_path'][-1] == bound['executor']['target'] for r in row['simulated_reverts']),
                'Slipstream simulated revert trace')
        require(result['executor'] == bound['executor'] and row['binding_hash'] == bound['binding_hash']
                and row['executed_runtime_sha256'][pid] == core['code_sha256']
                and row['call_data'] == bound['transaction']['data'] and row['spent'] == q['consumedIn']
                and row['received'] == q['grossBuyAmount'] and row['unspent'] == q.get('unusedInputBudget', '0')
                and row['allowance_before'] == bound['max_input']
                and row['allowance_after'] == str(int(bound['max_input']) - int(row['spent']))
                and row['rejected'] == ['allowance', 'expired', 'caller',
                                        'max_input' if bound['exact_out'] else 'min_output', 'inactive_callback'],
                'Slipstream VM settlement')
        row.update(quote_id=q['quoteId'], plan_hash=q['planHash'], kind=q['kind'],
                   http_build_hash=source['build']['buildHash'],
                   mock_funding_build_hash=source['fundingBuild']['buildHash'],
                   mock_simulation_build_hash=source['simulationBuild']['buildHash'],
                   mock_fee_build_hash=source['feeBuild']['buildHash'])
        if revm_input is not None:
            row['pool_storage_delta'] = pool_delta(before, row['storage_writes'], row.pop('pool_storage_final'))
    result.update(scope='BASE_ARCHIVED_SINGLE_SLIPSTREAM', block=block, prestate=proof, report_sha256=sha,
                  synthetic_erc20=True, executor_deployed_on_chain=False, production=False,
                  transactions_submitted=False, passed=True)
    if grid_sha256 is not None:
        result['grid_sha256'] = grid_sha256
    if revm_input is not None:
        # The split exporter's Uni fee-growth exception never applies to this pool.
        require(all(not row['zero_initialized_fee_growth'] for row in result['rows']),
                'Unproven Slipstream fee-growth read')
        export_image(revm_input, grid_sha256, job, result.pop('image'), result)
    return result


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--revm-input', type=Path,
                        help='Export the single-pool archive and Ganache reference for signed replay')
    for name in ('grid', 'archive', 'output'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    if args.revm_input is not None:
        require(args.revm_input.resolve() != args.output.resolve() and not args.revm_input.exists()
                and not args.output.exists(), 'Slipstream export requires two new paths')
    data, grid_sha256 = read(args.grid)
    result = verify(data, args.archive, revm_input=args.revm_input, grid_sha256=grid_sha256)
    write_new(args.output, (json.dumps(result, indent=2) + '\n').encode())
    print(f"Verified {len(result['rows'])} archived Base Slipstream HTTP builds, fees, calls and simulated reverts.")
