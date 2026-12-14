#!/usr/bin/env python3
"""Prepare or verify same-block V2 getPair proofs for the normal Parser replay."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory

from grid_parity import digest, parse_json, read, require
from grid_parser_process import original_reports
from r01_public_catalog_capture import MAX_BYTES, request, write_new


CHAINS = {
    'ethereum-uniswap-v2': 'evm:1',
    'ethereum-uniswap-v2-dai-weth': 'evm:1',
    'bsc-pancake-v2': 'evm:56',
}
MISSING = ['MISSING_FACTORY_PAIR_FORWARD_PROOF', 'MISSING_FACTORY_PAIR_REVERSE_PROOF']


def generate_fields(reports, output, supplement=None):
    # Derive requests from the pinned state, never from operator-supplied keys.
    # With a supplement, the same verifier reopens both tries and executes
    # getPair in both directions in the archived factory runtime.
    originals = original_reports(reports)
    command = ['node', Path(__file__).with_name('grid_parser_fields.cjs'), reports, output]
    if supplement is not None:
        command.append(supplement)
    subprocess.run(command, check=True, timeout=300)
    fields, _ = read(output)
    require(sorted(r['archive_id'] for r in fields['rows']) == sorted(originals)
            and all(r['report_sha256'] == originals[r['archive_id']][1] for r in fields['rows']),
            'factory field source mismatch')
    return fields


def requests_for(fields):
    groups = {}
    seen = set()
    for row in fields['rows']:
        name = row['archive_id']
        require(name not in seen, 'duplicate factory case')
        seen.add(name)
        if row['missing'] == []:
            continue
        require(name in CHAINS and row['missing'] == MISSING, 'unsupported missing state')
        address, block = row['factory'], row['block_hash']
        req = row['factory_request']
        keys = req['params'][1]
        anchor = dict(blockHash=block, requireCanonical=True)
        require(re.fullmatch('0x[0-9a-f]{40}', address) and re.fullmatch('0x[0-9a-f]{64}', block)
                and isinstance(keys, list) and len(keys) == 2
                and all(re.fullmatch('0x[0-9a-f]{64}', key) for key in keys)
                and req == dict(method='eth_getProof', params=[address, keys, anchor])
                and req['params'][2]['requireCanonical'] is True, 'invalid factory request')
        chain = CHAINS[name]
        group = groups.setdefault((chain, address, block), dict(
            chain_key=chain, archive_ids=[],
            request=dict(jsonrpc='2.0', id=len(groups) + 1, method='eth_getProof', params=[address, [], anchor])))
        group['archive_ids'].append(name)
        slots = group['request']['params'][1]
        slots.extend(keys)
        require(len(slots) == len(set(slots)), 'duplicate mapping slot')
    return list(groups.values())


def split_response(group, response):
    req = group['request']
    address, keys, anchor = req['params']
    require(isinstance(response, dict) and set(response) == {'jsonrpc', 'id', 'result'}
            and response['jsonrpc'] == '2.0' and type(response['id']) is int and response['id'] == req['id'],
            'factory RPC response mismatch')
    proof = response['result']
    require(isinstance(proof, dict) and isinstance(proof.get('address'), str)
            and proof['address'].lower() == address and isinstance(proof.get('storageProof'), list),
            'wrong factory account')
    entries = {}
    for slot in proof['storageProof']:
        require(isinstance(slot, dict) and isinstance(slot.get('key'), str)
                and re.fullmatch('0x[0-9a-fA-F]{1,64}', slot['key']), 'invalid mapping slot')
        key = f"0x{int(slot['key'], 16):064x}"
        require(key not in entries and key in keys, 'duplicate or unrelated mapping slot')
        entries[key] = slot
    require(len(entries) == len(keys), 'missing mapping slot')
    return [dict(archive_id=name, block_hash=anchor['blockHash'],
                 proof=dict(proof, storageProof=[entries[k] for k in keys[2*i:2*i+2]]))
            for i, name in enumerate(group['archive_ids'])]


def encode(value):
    return (json.dumps(value, indent=2, allow_nan=False) + '\n').encode()


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    cli.add_argument('reports', type=Path)
    cli.add_argument('output', type=Path)
    source = cli.add_mutually_exclusive_group()
    source.add_argument('--responses', type=Path, help='Directory of <request id>.json RPC responses')
    source.add_argument('--rpc', action='append', nargs=2, metavar=('CHAIN_KEY', 'HTTPS_URL_ENV'))
    cli.add_argument('--partial', action='store_true', help='Allow a nonempty verified subset')
    args = cli.parse_args(argv)
    endpoints = dict(args.rpc or [])
    require(len(endpoints) == len(args.rpc or []) and set(endpoints) <= set(CHAINS.values())
            and all(os.environ.get(env) for env in endpoints.values()), 'invalid chain or missing endpoint')
    if args.responses:
        require(args.responses.is_dir(), 'missing responses directory')
    out = args.output
    out.mkdir(parents=True)
    fields = generate_fields(args.reports, out / 'parser-fields.json')
    groups = requests_for(fields)
    write_new(out / 'requests.json', encode(dict(groups=groups)))
    rows, missing = [], []
    for group in groups:
        chain, req = group['chain_key'], group['request']
        file = f"{req['id']}.json"
        if args.responses and (args.responses / file).is_file():
            with (args.responses / file).open('rb') as stream:
                raw = stream.read(MAX_BYTES + 1)
            require(len(raw) <= MAX_BYTES, 'factory response size limit')
        elif chain in endpoints:
            try:
                status, raw, _ = request(os.environ[endpoints[chain]], encode(req), MAX_BYTES)
            except (OSError, ValueError):
                raise ValueError(f'{chain}: factory request failed') from None
            require(status == 200, 'factory request failed')
        else:
            missing.extend(group['archive_ids'])
            continue
        rows.extend(split_response(group, parse_json(raw)))
        write_new(out / 'responses' / file, raw)
    verified = [row['archive_id'] for row in rows]
    if rows:
        data = encode(dict(rows=rows))
        with TemporaryDirectory(dir=out) as tmp:
            candidate = Path(tmp) / 'candidate.json'
            write_new(candidate, data)
            checked = generate_fields(args.reports, Path(tmp) / 'fields.json', candidate)
            by_id = {r['archive_id']: r for r in checked['rows']}
            require(all(by_id[name]['missing'] == [] and by_id[name]['factory_proof'] == row['proof']
                        and by_id[name]['supplement_sha256'] == digest(data)
                        for name, row in zip(verified, rows, strict=True)), 'factory verification mismatch')
        write_new(out / 'supplement.json', data)
    summary = dict(complete=not missing, missing=missing, verified=verified)
    write_new(out / 'summary.json', encode(summary))
    print(json.dumps(summary))
    return 0 if not missing or not (args.responses or endpoints) or (args.partial and rows) else 1


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (KeyError, OSError, ValueError, TypeError, IndexError, subprocess.SubprocessError) as exc:
        sys.exit(f'Factory proof collection failed: {exc}')
