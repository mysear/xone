#!/usr/bin/env python3
"""Changing the Router answer must not change any independently simulated amount."""

import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory

from grid_v3 import DEPLOYMENTS, requests, require


def main():
    grid, archive = map(Path, sys.argv[1:])
    data = json.loads(grid.read_bytes())
    expected = {}
    for entry in DEPLOYMENTS:
        if not entry.name.endswith(('-v3', '-slipstream')):
            continue
        report = json.loads((archive / entry.name / 'report.json').read_bytes())
        body = report['parser_baseline']['body']
        for call in requests(data['rows'], body['pools'][0], body['reference']):
            index = call['index']
            response = data['rows'][index]['response']
            field = 'consumedIn' if response['kind'] == 'EXACT_IN' else 'requiredSellAmount'
            expected[index] = response[field], response['grossBuyAmount']
            answer = 'grossBuyAmount' if field == 'consumedIn' else field
            response[answer] = str(int(response[answer]) + 1)
    with TemporaryDirectory() as directory:
        altered = Path(directory) / 'altered.json'
        output = Path(directory) / 'result.json'
        altered.write_text(json.dumps(data))
        result = subprocess.run([sys.executable, Path(__file__).with_name('grid_v3.py'),
                                 altered, archive, output], timeout=120)
        require(result.returncode == 1, 'V3_ACCEPTED_TAMPERING')
        actual = json.loads(output.read_bytes())
        require(set(actual['errors']) == {f'V3_AMOUNT_DIFFERENCE:{i}' for i in expected},
                'V3_INCOMPLETE_REJECTIONS')
        require(len(expected) == 32 and expected == {
            row['index']: (row['amount_in'], row['amount_out']) for row in actual['rows']
        }, 'V3_SIMULATION_CHANGED')
    print('Rejected 32 altered V3 answers while preserving original swap amounts.')


if __name__ == '__main__':
    main()
