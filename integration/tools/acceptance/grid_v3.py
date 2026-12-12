#!/usr/bin/env python3
"""Bind the four V3 quote requests per pool to pinned fixed-height prestate."""

import argparse
import io
import json
from pathlib import Path
import subprocess
import tarfile
from tempfile import TemporaryDirectory

from r01_fixed_evm_replay import ARCHIVES, BASE, DEPLOYMENTS, ETHEREUM_ARCHIVE, NORMAL
from r01_public_catalog import ROOT, require, sha256
from r01_public_catalog_capture import reference, write_new
from r01_public_catalog_slipstream_archive import merge


SOURCES = {
    'ethereum': ETHEREUM_ARCHIVE,
    'base': 'fixed-evm-2026-11-28.tar.gz',
    'polygon': 'fixed-evm-2026-11-28.tar.gz',
    'optimism': 'op-arbitrum-fixed-2026-11-28.tar.gz',
    'arbitrum': 'op-arbitrum-fixed-2026-11-28.tar.gz',
    'avalanche': 'avalanche-uniswap-v3-101597996.tar.gz',
    'bsc': 'bsc-pancake-v3-136166651.tar.gz',
}


def slipstream_state(archive, state):
    source = NORMAL.relative_to(ROOT) / 'base-slipstream-dependencies.hoknqrom'
    with TemporaryDirectory(dir=ROOT / 'integration/artifacts/local') as directory:
        proofs, codes = [], []
        for member in archive:
            path = Path(member.name)
            if path.parent != source or not path.name.endswith('.json'):
                continue
            if path.name.startswith(('context-proof-', 'ticks-proof-')):
                refs = proofs
            elif path.name.endswith('.code.json'):
                refs = codes
            else:
                continue
            target = Path(directory) / path.name
            write_new(target, archive.extractfile(member).read())
            refs.append(reference(target))
        return merge(state, proofs, codes)


def prestate(entry, block):
    filename = SOURCES[entry.chain]
    raw = (BASE / 'evidence' / filename).read_bytes()
    require(sha256(raw) == ARCHIVES[filename], 'V3_ARCHIVE_HASH')
    suffix = '-v2' if entry.chain in ('base', 'arbitrum', 'bsc') else ''
    member = (BASE.relative_to(ROOT) / 'evm-continuation-v2' / entry.block
              / f'prestate-evidence{suffix}.json')
    with tarfile.open(fileobj=io.BytesIO(raw)) as archive:
        evidence = archive.extractfile(str(member)).read()
        state = json.loads(evidence)
        if entry.name.endswith('-slipstream'):
            state = slipstream_state(archive, state)
    header = state['block']
    require(not state['missing_proofs'] and state['chain'] == entry.chain
            and block['chain_key'] == f"evm:{state['chain_id']}"
            and block['hash'] == header['hash'] == state['expected_block_hash']
            and block['number_or_slot'] == entry.height == int(header['number'], 16)
            and block['timestamp_ms'] == int(header['timestamp'], 16) * 1000,
            f'V3_BLOCK:{entry.name}')
    accounts = []
    for account in state['deployments']:
        proof = account['proof']
        accounts.append(dict(address=account['address'], code=account['code'],
                             codeHash=proof['codeHash'],
                             storage=[[v['key'], v['value']] for v in proof['storageProof']]))
    return accounts, dict(archive_sha256=ARCHIVES[filename], prestate_sha256=sha256(evidence),
                          archive_file=filename, member=str(member), block_hash=header['hash'])


def requests(rows, pool, reference):
    seen = set()
    calls = []
    pair = (pool['token0'], pool['token1'])
    for index, row in enumerate(rows):
        req = row['request']
        tokens = (req['sellToken'], req['buyToken'])
        if req['chainKey'] != reference['block']['chain_key'] or tokens not in (pair, pair[::-1]):
            continue
        response = row['response']
        route, = response['routes']
        edge, = route.get('path', route)['edges']
        if edge['pool_id'] != pool['pool_id']:
            continue
        zero = tokens == pair
        kind = req['kind']
        if pool.get('slipstream_context'):
            origin = pool['slipstream_context']['view_origin']
            require(req.get('caller', origin) == origin, 'V3_SLIPSTREAM_ORIGIN')
        require(row['http_status'] == 200 and response['snapshotRef'] == reference
                and edge['protocol'] == pool['protocol'] and edge['zero_for_one'] is zero
                and kind == response['kind'] and kind in ('EXACT_IN', 'EXACT_OUT')
                and (zero, kind) not in seen, f'V3_GRID_BINDING:{index}')
        seen.add((zero, kind))
        amount = req['sellAmount' if kind == 'EXACT_IN' else 'buyAmount']
        require(str(int(amount)) == amount and 0 < int(amount) < 2**255, 'V3_AMOUNT')
        calls.append(dict(index=index, zero=zero, specified=amount if kind == 'EXACT_IN' else '-' + amount))
    require(len(seen) == 4, f"V3_GRID_INCOMPLETE:{pool['pool_id']}")
    return calls


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ('grid', 'archive', 'output'):
        parser.add_argument(arg, type=Path)
    args = parser.parse_args()
    grid = args.grid.read_bytes()
    rows = json.loads(grid)['rows']
    jobs, bindings = [], {}
    for entry in DEPLOYMENTS:
        if not entry.name.endswith(('-v3', '-slipstream')):
            continue
        raw = (args.archive / entry.name / 'report.json').read_bytes()
        report = json.loads(raw)
        require(report['id'] == entry.name and report['chain'] == entry.chain
                and report['parser_baseline']['status'] == 200, 'V3_REPORT')
        body = report['parser_baseline']['body']
        pool, = body['pools']
        block = body['reference']['block']
        accounts, proof = prestate(entry, block)
        calls = requests(rows, pool, body['reference'])
        jobs.append(dict(pool=pool['pool_id'], tokens=[pool['token0'], pool['token1']],
                         origin=(pool.get('slipstream_context') or {}).get('view_origin'),
                         block=block, accounts=accounts, calls=calls))
        for call in calls:
            bindings[call['index']] = dict(archive_id=entry.name, report_sha256=sha256(raw),
                                           engine='ARCHIVED_V3_POOL_EVM', proof=proof)
    require(len(bindings) == 32, 'V3_GRID_COUNT')
    result = subprocess.run(['node', Path(__file__).with_suffix('.cjs')],
                            input=json.dumps(jobs), text=True, stdout=subprocess.PIPE, check=True)
    output, errors = [], []
    for row in json.loads(result.stdout):
        index = row['index']
        binding = bindings.pop(index)
        response = rows[index]['response']
        field = 'consumedIn' if response['kind'] == 'EXACT_IN' else 'requiredSellAmount'
        if row['amount_in'] != response[field] or row['amount_out'] != response['grossBuyAmount']:
            errors.append(f'V3_AMOUNT_DIFFERENCE:{index}')
        row['proof'].update(binding.pop('proof'))
        output.append({**binding, **row})
    require(not bindings, 'V3_VM_INCOMPLETE')
    payload = dict(grid_sha256=sha256(grid), rows=sorted(output, key=lambda r: r['index']), errors=errors)
    write_new(args.output, (json.dumps(payload, indent=2) + '\n').encode())
    return int(bool(errors))


if __name__ == '__main__':
    raise SystemExit(main())
