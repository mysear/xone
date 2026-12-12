#!/usr/bin/env python3
"""Exercise the local Bank verifier with the original grid and isolated mutations."""
from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from bank_grid_parity import GENERATIONS, QUOTE_VIEW, SNAPSHOT, canonical, validate_grid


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
        verify(directory, 'baseline', grid, snapshot)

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
        verify(directory, 'output', altered, snapshot, expected_error=forged_error)

        if plans:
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
        else:
            altered = deepcopy(grid)
            altered['rows'][mixed]['execution_plan'] = {}
            verify(directory, 'mixed-mode', altered, snapshot, expected_error='unexpected plan in estimate grid')
    print(f'Verified 16 local Bank quotes and rejected {18 if plans else 10} isolated mutations.')


if __name__ == '__main__':
    main()
