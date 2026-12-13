#!/usr/bin/env python3
"""Compare the fixed EVM grid. Only --run creates fresh offline VM evidence."""
import argparse
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
from pathlib import Path
import re
import subprocess
import sys

from quote_window_coverage import QUOTE_DIRECTIONS, protocol_family, single_pool_amounts

# Canonical SHA256 of [reference, pools, forward request, original recipient delta].
# Pin the fixed regression inputs independently of report paths and execution logs.
PINS = {
    'arbitrum-uniswap-v3': '34cb730ff479035ee15766daac1b9a3c76bf0d2530abc20208d4b9662bda4a29',
    'avalanche-lfj-v21': 'b24dd90fcaa9a296cc5bfc4656a9ab481cf65ae8d0c8897e080e0abb9b1fd491',
    'avalanche-uniswap-v3': 'ce7cd90d614f3cf5c44ca86a95cf2e02dabaf58aa0959e65bb82fb23f35e1c7c',
    'base-aerodrome-slipstream': 'a046399a3dafa643420645028af93d4362a508f225bf1070f991402ce5ecd240',
    'base-aerodrome-v2': '3eeb3edcfcef87bafd1daee322f90392b0c4fdab29545dc23c428cd8d3f62213',
    'base-uniswap-v3': '996c9dd5383468528163b0d0316b9c6c61b9b21433eaeb6a855a3b10c596a2e2',
    'bsc-pancake-v2': '2abb13b399db8837c33a6c718d7c77363398520cea85b7ec426d3b0d2f43f16a',
    'bsc-pancake-v3': '1fc0a2b5850c54c89dcc27a0cf55cfe9bf33b01e31a2cc4fcb7d79281f3426d1',
    'ethereum-uniswap-v2-dai-weth': '90ba1de9ce4d25842d31546e21a6809b72b66b13625120de3abbae19ddb61f44',
    'ethereum-uniswap-v2': 'cb97b6a903197dcb4ac6332165856d2f276572528430f4f75255336e52c1ecce',
    'ethereum-uniswap-v3': '095a54ec4771782319b15a99d1870df26dcdc17106943a8aab4485d0d259c812',
    'optimism-uniswap-v3': '6ecc127241a15a6d4433295c592c15eae82a599df875b293ddfe82ffc5d55ab6',
    'optimism-velodrome-v2': '3b542251754405b061ef38fb22aec4e3d561ae67ff99bacef7e1d157cba86f83',
    'polygon-uniswap-v3': 'e6758ba3f8fb89e93204cfca547e38b3a519c10b4b6fb83a0c82f8581653573f',
}
COMMANDS = {
    'v2': ('node', 'grid_v2.cjs', 'ORIGINAL_V2_POOL_RUNTIME_OFFLINE_EVM'),
    'v3': (sys.executable, 'grid_v3.py', 'ARCHIVED_V3_POOL_EVM'),
    'lfj': ('node', 'grid_lfj.cjs', 'ARCHIVED_LFJ_PAIR_GETTERS_EVM'),
}
INVALID = (ValueError, KeyError, TypeError, AttributeError, IndexError, OSError)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), 'duplicate JSON field')
    return obj


def finite_number(value):
    number = float(value)
    require(math.isfinite(number), 'non-finite JSON number')
    return number


def parse_json(raw):
    return json.loads(raw.decode('utf-8'), object_pairs_hook=unique,
                      parse_float=finite_number, parse_constant=finite_number)


def read(path):
    raw = path.read_bytes()
    return parse_json(raw), digest(raw)


def fixed_input_digest(name, report):
    """Authenticate the fixed regression inputs, independently of per-run diagnostics."""
    body = report['parser_baseline']['body']
    data = [body['reference'], body['pools'], report['quote_request'], report['original_VM_recipient_delta']]
    actual = digest(json.dumps(data, sort_keys=True, separators=(',', ':'), allow_nan=False).encode())
    require(report['id'] == name and actual == PINS[name], 'fixed input mismatch')
    return actual


def archives(directory, errors):
    result = {}
    for name in PINS:
        try:
            a, sha = read(directory / name / 'report.json')
            fixed_input_digest(name, a)
            body = a['parser_baseline']['body']
            pool, = body['pools']
            key = pool['chain_key'], pool['pool_id']
            require(key not in result, 'duplicate archived pool')
            result[key] = (name, sha, pool, body['reference'], a['quote_request'], str(a['original_VM_recipient_delta']))
        except INVALID as exc:
            errors.append(f'{name}: {exc}')
    return result


def run_engine(name, grid, directory, output):
    runtime, filename, _ = COMMANDS[name]
    script = Path(__file__).with_name(filename).resolve()
    command = [runtime, str(script), str(grid), str(directory), str(output)]
    record = dict(command=command, exit_code=None)
    try:
        record['script_sha256'] = digest(script.read_bytes())
        with output.with_suffix('.log').open('xb') as log:
            process = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, timeout=600)
        require(record['script_sha256'] == digest(script.read_bytes()), 'script changed during run')
        record['exit_code'] = process.returncode
    except (OSError, ValueError, subprocess.TimeoutExpired) as exc:
        record['error'] = str(exc)
    return record


def references(paths, grid_sha, count, records, errors):
    refs = defaultdict(list)
    for name, path in paths.items():
        record = records.setdefault(name, {})
        record['path'] = str(path)
        try:
            data, record['sha256'] = read(path)
            require(data['grid_sha256'] == grid_sha, 'different input grid')
            if data.get('errors'):
                errors.append(f"{name}: {data['errors']}")
            for row in data['rows']:
                index = row['index']
                require(type(index) is int and 0 <= index < count, 'invalid evidence index')
                refs[index].append((name, row))
        except INVALID as exc:
            errors.append(f'{name}: {exc}')
    return refs


def bind(row, samples, case):
    req, quote = row['request'], row['response']
    kind = quote['kind']
    route, = quote['routes']
    path = route['path'] if kind == 'EXACT_IN' else route
    edge, = path['edges']
    token0, token1, sold, bought = single_pool_amounts(quote, route, path, edge)
    chain, pool_id = quote['chainKey'], edge['pool_id']
    name, sha, pool, ref, forward, original = samples[chain, pool_id]
    zero = edge['zero_for_one']
    profile = pool['protocol']
    case.update(archive_id=name, report_sha256=sha, chain=chain, pool_id=pool_id,
                family=protocol_family(profile), kind=kind, zero_for_one=zero,
                amount_in=sold, amount_out=bought)
    require(row['http_status'] == 200 and quote['snapshotRef'] == ref and
            (kind, zero) in QUOTE_DIRECTIONS and profile == edge['protocol'] and
            (token0, token1) == (pool['token0'], pool['token1']), 'snapshot or pool mismatch')
    require(req['kind'] == kind and req['chainKey'] == chain and
            [req['sellToken'], req['buyToken']] == path['tokens'], 'request mismatch')
    if kind == 'EXACT_IN':
        expected = forward['sellAmount'] if req['sellToken'] == forward['sellToken'] else original
        require(req['sellAmount'] == sold == expected, 'fixed sell amount mismatch')
    else:
        require(req['buyAmount'] == quote['buyAmount'], 'target mismatch')
        case['target'] = req['buyAmount']
    if profile == 'lfj-lb-v21':
        return 'lfj'
    return 'v3' if profile in ('uniswap-v3', 'aerodrome-slipstream-context', 'pancake-v3-bsc-lm-v4') else 'v2'


def compare(case, expected, evidence):
    require(len(evidence) == 1, f'expected one reference, got {len(evidence)}')
    name, row = evidence[0]
    require(name == expected and row['engine'] == COMMANDS[name][2], 'engine mismatch')
    require(all(row[key] == case[key] for key in ('archive_id', 'report_sha256')), 'archive mismatch')
    for field in ('runtime_sha256', 'archive_sha256'):
        require(re.fullmatch('[0-9a-f]{64}', row['proof'][field]), 'invalid ' + field)
    for key in ('amount_in', 'amount_out'):
        value = row[key]
        require(isinstance(value, str) and re.fullmatch('[1-9][0-9]{0,77}', value), 'invalid ' + key)
        case['reference_' + key] = value
        case['delta_' + key] = str(int(case[key]) - int(value))
    require(all(row[key] == case[key] for key in ('amount_in', 'amount_out')), 'amount mismatch')


def coverage(samples, cases, errors):
    groups = defaultdict(list)
    for case in cases:
        if 'archive_id' in case:
            groups[case['archive_id'], case['kind'], case['zero_for_one']].append(case)
    pools, families = {}, {}
    for name, _, pool, *_ in samples.values():
        total = 0
        for kind, zero in QUOTE_DIRECTIONS:
            rows = groups[name, kind, zero]
            if len(rows) != 1:
                errors.append(f'{name} {kind} {zero}: got {len(rows)} rows')
                continue
            case = rows[0]
            if kind == 'EXACT_OUT' and 'error' not in case:
                forward = groups[name, 'EXACT_IN', zero]
                if len(forward) != 1 or case['target'] != forward[0]['amount_out']:
                    case['error'] = 'target differs from same-direction exact input output'
                    errors.append(f"{case['index']}: {case['error']}")
            total += 'error' not in case
        pools[name] = total
        key = pool['chain_key'] + '/' + protocol_family(pool['protocol'])
        # Never merge directions from two Ethereum V2 pools.
        families[key] = max(families.get(key, 0), total)
    return pools, families


def evaluate(grid, directory, output, inputs):
    errors, records, cases = [], {}, []
    samples = archives(directory, errors)
    grid_sha = None
    try:
        data, grid_sha = read(grid)
        rows = data['rows']
        require(isinstance(rows, list) and len(rows) == 56 and data['errors'] == [] and
                data['source'] == 'FIXED_EVM_PARSER_ARCHIVE' and data['offline'] is True and
                data['production'] is False and data['freshness_claimed'] is False and
                data['expected_requests'] == data['single_pool_cells'] == 56 and data['mixed_routes'] == 0,
                'invalid fixed grid')
        if inputs:
            paths = dict(zip(COMMANDS, inputs, strict=True))
        else:
            folder = output.with_name(output.name + '.evidence')
            folder.mkdir()
            paths = {name: folder / (name + '.json') for name in COMMANDS}
            with ThreadPoolExecutor(max_workers=3) as executor:
                jobs = {name: executor.submit(run_engine, name, grid, directory, path)
                        for name, path in paths.items()}
                for name, job in jobs.items():
                    records[name] = job.result()
                    if records[name]['exit_code'] != 0:
                        errors.append(name + ' engine failed')
            require(digest(grid.read_bytes()) == grid_sha, 'grid changed during replay')
        refs = references(paths, grid_sha, len(rows), records, errors)
        for index, row in enumerate(rows):
            case = dict(index=index)
            cases.append(case)
            try:
                engine = bind(row, samples, case)
                compare(case, engine, refs[index])
            except INVALID as exc:
                case['error'] = str(exc)
                errors.append(f'{index}: {exc}')
    except INVALID as exc:
        errors.append(str(exc))
    pools, families = coverage(samples, cases, errors)
    matched, cells = sum(pools.values()), sum(families.values())
    if (len(pools), matched, len(families), cells) != (14, 56, 13, 52):
        errors.append('incomplete fixed EVM matrix')
    return dict(scope='FIXED_EVM_OFFLINE_VM' if not inputs else 'SUPPLIED_FILES_COMPARISON_ONLY',
                production=False, freshness_claimed=False, grid_sha256=grid_sha, evidence=records,
                matched_rows=matched, matched_cells=cells, by_archive=pools, by_chain_family=families,
                independent_amount_parity_verified=not inputs and not errors, rows=cases, errors=errors)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ('grid', 'directory', 'output'):
        parser.add_argument(key, type=Path)
    parser.add_argument('--run', action='store_true')
    parser.add_argument('inputs', nargs='*', type=Path, help='existing v2.json v3.json lfj.json')
    args = parser.parse_args()
    if len(args.inputs) != (0 if args.run else 3):
        parser.error('choose --run or three existing proof files')
    with args.output.open('x') as stream:
        result = evaluate(args.grid, args.directory, args.output, args.inputs)
        json.dump(result, stream, indent=2)
        stream.write('\n')
    print(json.dumps({k: result[k] for k in ('scope', 'matched_rows', 'matched_cells',
                                             'independent_amount_parity_verified', 'errors')}))
    return int(bool(result['errors']))


if __name__ == '__main__':
    sys.exit(main())
