#!/usr/bin/env python3
"""Exercise the local Bank verifier with the original grid and isolated mutations."""
from copy import deepcopy
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory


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
                 and report['matched_hops'] == 20 and len(report['rows']) == 16)
    else:
        valid = run.returncode == 1 and bool(errors)
        if expected_error:
            valid = valid and expected_error in json.dumps(errors)
    if not valid:
        raise AssertionError((name, run.returncode, str(errors)[:800]))


def main():
    source, snapshot = map(Path, sys.argv[1:])
    grid = json.loads(source.read_bytes())
    rows = grid['rows']
    single = [i for i, row in enumerate(rows) if row['request']['kind'] == 'EXACT_IN'
              and row['request']['constraints']['maxHops'] == 1]
    mixed = next(i for i, row in enumerate(rows) if row['request']['kind'] == 'EXACT_OUT'
                 and len(row['response']['routes'][0]['edges']) == 2)
    with TemporaryDirectory() as temp:
        directory = Path(temp)
        verify(directory, 'baseline', grid, snapshot)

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
        verify(directory, 'intermediate', altered, snapshot, expected_error='native amount mismatch')

        altered = deepcopy(grid)
        quote = altered['rows'][single[0]]['response']
        route = quote['routes'][0]
        forged = str(int(quote['grossBuyAmount']) + 1)
        quote['grossBuyAmount'] = route['amount_out'] = route['path']['amount_out'] = forged
        quote['quality']['singleRouteBaseline']['grossBuyAmount'] = forged
        verify(directory, 'output', altered, snapshot, expected_error='native amount mismatch')
    print('Verified 16 local Bank quotes and rejected six isolated mutations.')


if __name__ == '__main__':
    main()
