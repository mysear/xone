#!/usr/bin/env python3
"""Exercise the local Bank verifier with the original grid and isolated mutations."""
from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from bank_grid_parity import GENERATIONS, QUOTE_VIEW, SNAPSHOT, canonical, inventory, validate_grid


def verify_generations(grid, snapshot):
    """Reconstruct partition hashes from the fixed Bank, independent of Router quotes."""
    families = {'raydium-cpmm-creator': 'raydium', 'raydium-clmm-static': 'rayclmm',
                'orca-whirlpools-static': 'orca'}
    reference = snapshot['reference']
    if canonical(snapshot) != SNAPSHOT or canonical(reference) != QUOTE_VIEW:
        raise AssertionError('wrong Bank or quote view')
    for version in (40, 41, 42, 43):
        expected = {}
        # The pinned fixture has one pool per protocol/adapter partition.
        for pool in snapshot['pools']:
            protocol, adapter = pool['protocol'], pool['adapter_version']
            caps = dict(schemaVersion=1, modelVersion=f'xone-protocol-capabilities/{version}',
                        protocol=protocol, adapterVersion=adapter, family=families[protocol],
                        quoteModes=['EXACT_IN', 'EXACT_OUT'], tokenBehavior=pool['token_behavior'],
                        requiresFundsContext=False, exactOutRouteScope='SINGLE_POOL_ORDERED_ALLOCATION',
                        executionPreparation=True, executionRouteScope='SINGLE_POOL_SINGLE_ROUTE',
                        unsignedTransaction=True, rpcSimulation=True, accountCreation=True,
                        nativeFunding=True, nativeSolTrading=False, independentSimulation=True,
                        walletSubmission=True, independentProductionVerification=False,
                        productionReady=False, executionBlocker=None)
            if version == 43:
                caps['exactOutCombinations'] = []
            expected[protocol] = canonical(dict(
                schemaVersion=1, parentViewId=QUOTE_VIEW, reference=reference, protocol=protocol,
                adapterVersion=adapter, stateHash=canonical([pool]), graphVersion=1, capabilities=caps))
        if expected != GENERATIONS[version]:
            raise AssertionError(f'wrong protocol commitments for v{version}')
        # Exercise generation selection without rerunning native math for each version.
        candidate = deepcopy(grid)
        for row in candidate['rows']:
            views = row['response']['protocolViewIds']
            for key in views:
                views[key] = expected[key.split('@')[0]]
        if validate_grid(candidate, snapshot) != (version, expected):
            raise AssertionError(f'wrong generation for v{version}')


def verify_inventory(report, snapshot):
    pools = {pool['pool_id']: pool for pool in snapshot['pools']}
    expected = {(pool['protocol'], pool_id, kind, zero) for pool_id, pool in pools.items()
                for kind in ('EXACT_IN', 'EXACT_OUT') for zero in (True, False)}
    cells, mixed = report['single_pool_cells'], report['mixed_route_indices']
    if (report['scope'] != 'SOLANA_LOCALNET_NATIVE_MATH' or report['production'] is not False
            or report['sbf_executed'] is not False or report['matched_cells'] != 12
            or len(cells) != 12 or len(mixed) != 4
            or sorted([c['row_index'] for c in cells] + mixed) != list(range(16))):
        raise AssertionError('wrong local Bank coverage or scope')
    for cell in cells:
        row = report['rows'][cell['row_index']]
        hop, = row['hops']
        proof = hop['proof']
        key = (cell['protocol'], cell['pool_id'], cell['kind'], cell['zero_for_one'])
        if (key != (proof['protocol'], proof['pool_id'], row['kind'], proof['zero_for_one'])
                or not cell['amounts'] == cell['reference'] == [proof['amount_in'], proof['amount_out']]
                or cell['deltas'] != ['0', '0']):
            raise AssertionError('cell does not match native swap')
        expected.remove(key)
    if expected or any(len(report['rows'][i]['hops']) != 2 for i in mixed):
        raise AssertionError('incomplete Bank matrix')
    # Fixed-template hashing normally rejects duplicate requests before the
    # inventory stage. Exercise a duplicate after native matching in isolation.
    cases = report['rows'].copy()
    cases[cells[0]['row_index']] = cases[cells[1]['row_index']]
    try:
        inventory(cases, pools)
    except ValueError as exc:
        if 'duplicate local Bank cell' not in str(exc):
            raise
    else:
        raise AssertionError('accepted duplicate protocol/mode/direction')


def verify(directory, name, grid, snapshot, *, expected_error=None):
    source = directory / f'{name}.json'
    output = directory / f'{name}.result.json'
    source.write_text(json.dumps(grid))
    run = subprocess.run([sys.executable, Path(__file__).with_name('bank_grid_parity.py'),
                          source, snapshot, output], timeout=180, capture_output=True)
    if not output.is_file():
        raise AssertionError((name, run.returncode, run.stderr[-800:]))
    report = json.loads(output.read_bytes())
    errors = report['errors']
    if name == 'baseline':
        valid = (run.returncode == 0 and errors == [] and report['matched_rows'] == 16
                 and report['matched_hops'] == 20 and len(report['rows']) == 16
                 and report['plan_replay'] is grid.get('plan_replay', False))
    else:
        valid = run.returncode == 1 and bool(errors)
        if expected_error:
            valid = valid and expected_error in json.dumps(errors)
    if not valid:
        raise AssertionError((name, run.returncode, str(errors)[:800]))
    return report


def main():
    source, snapshot = map(Path, sys.argv[1:])
    grid = json.loads(source.read_bytes())
    verify_generations(grid, json.loads(snapshot.read_bytes()))
    rows = grid['rows']
    plans = grid.get('plan_replay', False)
    forged_error = 'plan binding mismatch' if plans else 'native amount mismatch'
    single = [i for i, row in enumerate(rows) if row['request']['kind'] == 'EXACT_IN'
              and row['request']['constraints']['maxHops'] == 1]
    mixed = next(i for i, row in enumerate(rows) if row['request']['kind'] == 'EXACT_OUT'
                 and len(row['response']['routes'][0]['edges']) == 2)
    with TemporaryDirectory() as temp:
        directory = Path(temp)
        baseline = verify(directory, 'baseline', grid, snapshot)
        verify_inventory(baseline, json.loads(snapshot.read_bytes()))

        altered = deepcopy(grid)
        views = altered['rows'][mixed]['response']['protocolViewIds']
        key = next(iter(views))
        protocol = key.split('@')[0]
        views[key] = next(other[protocol] for other in GENERATIONS.values()
                          if other[protocol] != views[key])
        verify(directory, 'mixed-versions', altered, snapshot,
               expected_error='mixed or unknown protocol view generation')

        altered = deepcopy(grid)
        for row in altered['rows']:
            views = row['response']['protocolViewIds']
            for key in views:
                views[key] = '0' * 64
        verify(directory, 'unknown-version', altered, snapshot,
               expected_error='mixed or unknown protocol view generation')

        altered = deepcopy(grid)
        views = altered['rows'][mixed]['response']['protocolViewIds']
        first_key, second_key = views
        views[first_key], views[second_key] = views[second_key], views[first_key]
        verify(directory, 'swapped-views', altered, snapshot, expected_error='protocol view mismatch')

        altered = deepcopy(grid)
        altered['rows'][single[0]]['response']['snapshotRef']['online_generation'] += 1
        verify(directory, 'generation', altered, snapshot)

        altered = deepcopy(grid)
        altered['rows'][single[0]] = rows[single[1]]
        verify(directory, 'duplicate', altered, snapshot)

        altered = deepcopy(grid)
        row = altered['rows'][mixed]
        row['request']['maxSellAmount'] = str(int(row['response']['requiredSellAmount']) - 1)
        verify(directory, 'insufficient-budget', altered, snapshot)

        altered = deepcopy(grid)
        quote = altered['rows'][mixed]['response']
        quote['unusedInputBudget'] = str(int(quote['unusedInputBudget']) + 1)
        verify(directory, 'unused-budget', altered, snapshot, expected_error='target or budget mismatch')

        # Keep both legs and settlement records consistent with the forged intermediate.
        altered = deepcopy(grid)
        quote = altered['rows'][mixed]['response']
        amounts = quote['routes'][0]['amounts']
        first, second = quote['routeSettlements'][0]['hops']
        amounts[1] = str(int(amounts[1]) + 1)
        first['amountDelivered'] = first['nextHopInput'] = second['amountIn'] = amounts[1]
        verify(directory, 'intermediate', altered, snapshot, expected_error=forged_error)

        altered = deepcopy(grid)
        quote = altered['rows'][single[0]]['response']
        route = quote['routes'][0]
        forged = str(int(quote['grossBuyAmount']) + 1)
        quote['grossBuyAmount'] = route['amount_out'] = route['path']['amount_out'] = forged
        quote['quality']['singleRouteBaseline']['grossBuyAmount'] = forged
        failed = verify(directory, 'output', altered, snapshot, expected_error=forged_error)
        if (failed['matched_cells'] != 11 or len(failed['mixed_route_indices']) != 4
                or any(c['row_index'] == single[0] for c in failed['single_pool_cells'])):
            raise AssertionError('failed swap counted in native coverage')

        if plans:
            altered = deepcopy(grid)
            row = altered['rows'][single[0]]
            plan = row['execution_plan']
            plan['min_buy_amount'] = row['response']['minBuyAmount'] = '0'
            plan['plan_hash'] = row['response']['planHash'] = canonical(
                {k: v for k, v in plan.items() if k != 'plan_hash'})
            verify(directory, 'rehashed-minimum', altered, snapshot, expected_error='wrong slippage minimum')

            altered = deepcopy(grid)
            row = altered['rows'][mixed]
            row['response']['maxSellAmount'] = row['execution_plan']['max_sell_amount'] = row['request']['maxSellAmount']
            verify(directory, 'uncapped-spend', altered, snapshot, expected_error='target or budget mismatch')

            for key in ('caller', 'recipient'):
                altered = deepcopy(grid)
                del altered['rows'][mixed]['request'][key]
                verify(directory, 'missing-' + key, altered, snapshot,
                       expected_error='missing plan or wrong test identity')

            altered = deepcopy(grid)
            del altered['rows'][mixed]['execution_plan']
            verify(directory, 'missing-plan', altered, snapshot,
                   expected_error='missing plan or wrong test identity')

            altered = deepcopy(grid)
            row = altered['rows'][mixed]
            row['execution_plan']['plan_hash'] = row['response']['planHash'] = '0' * 64
            verify(directory, 'plan-hash', altered, snapshot, expected_error='plan hash mismatch')

            altered = deepcopy(grid)
            altered['rows'][mixed]['execution_plan']['snapshot']['online_generation'] += 1
            verify(directory, 'plan-snapshot', altered, snapshot, expected_error='plan binding mismatch')

            altered = deepcopy(grid)
            edge = altered['rows'][mixed]['execution_plan']['allocation']['routes'][0]['edges'][0]
            edge['zero_for_one'] = not edge['zero_for_one']
            verify(directory, 'direction', altered, snapshot, expected_error='plan binding mismatch')

            altered = deepcopy(grid)
            altered['rows'][single[0]]['execution_plan']['allocation']['sell_amount'] = '0'
            verify(directory, 'plan-input', altered, snapshot, expected_error='plan input mismatch')

            altered = deepcopy(grid)
            altered['rows'][mixed]['execution_plan']['allocation']['required_input'] = '0'
            verify(directory, 'plan-target', altered, snapshot, expected_error='plan target or budget mismatch')

            altered = deepcopy(grid)
            del altered['rows'][single[0]]['response']['executionBinding']
            verify(directory, 'missing-binding', altered, snapshot)

            altered = deepcopy(grid)
            altered['rows'][single[0]]['response']['quoteId'] = '0' * 64
            verify(directory, 'wrong-quote-id', altered, snapshot)

            # Even a self-consistent quote ID cannot attest a reversed step order.
            altered = deepcopy(grid)
            q = altered['rows'][mixed]['response']
            q['executionBinding']['steps'].reverse()
            q['executionBindingHash'] = canonical(q['executionBinding'])
            q['quoteId'] = 'xo-' + canonical(dict(
                request_hash=q['requestHash'], plan_hash=q['planHash'],
                expires=q['validity']['expiresAtMs'], route_settlement_hash=q['routeSettlementHash'],
                execution_binding_hash=q['executionBindingHash']))
            verify(directory, 'rehashed-binding-order', altered, snapshot)
        else:
            altered = deepcopy(grid)
            altered['rows'][mixed]['execution_plan'] = {}
            verify(directory, 'mixed-mode', altered, snapshot, expected_error='unexpected plan in estimate grid')
    print(f'Verified 12 local Bank cells, 4 mixed routes and rejected {23 if plans else 11} isolated mutations.')


if __name__ == '__main__':
    main()
