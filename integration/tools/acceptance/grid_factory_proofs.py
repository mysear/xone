#!/usr/bin/env python3
"""Prepare or verify same-block V2 getPair proofs for the normal Parser replay."""
import argparse
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory
from urllib.error import HTTPError, URLError

from grid_parity import digest, parse_json, read, require
from grid_parser_process import original_reports
from r01_fixed_evm_replay import DEPLOYMENTS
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
    originals = original_reports(reports) if reports is not None else None
    source = reports if reports is not None else '--from-archives'
    command = ['node', Path(__file__).with_name('grid_parser_fields.cjs'), source, output]
    if supplement is not None:
        command.append(supplement)
    subprocess.run(command, check=True, timeout=300)
    fields, _ = read(output)
    if originals is None:
        require([r['archive_id'] for r in fields['rows']] == list(CHAINS)
                and all('report_sha256' not in r for r in fields['rows']), 'factory archive source mismatch')
    else:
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


def transport_requests(group, single_slot, by_number):
    """Keep the hash-bound logical request even when the wire selector is numeric."""
    req = group['request']
    address, keys, anchor = req['params']
    if not single_slot and not by_number:
        return [req]
    if by_number:
        heights = {entry.name: entry.height for entry in DEPLOYMENTS}
        selected = {heights[name] for name in group['archive_ids']}
        require(len(selected) == 1, 'inconsistent factory archive heights')
        anchor = hex(selected.pop())
    # Distinct IDs keep the original, numbered and per-slot files unambiguous.
    base = req['id'] * 100 + (10 if by_number else 0)
    if single_slot:
        return [dict(req, id=base + i, params=[address, [key], anchor]) for i, key in enumerate(keys, 1)]
    return [dict(req, id=base, params=[address, keys, anchor])]


def checked_proof(chain, req, response):
    address, keys, _ = req['params']
    context = f"{chain}: factory wire id {req['id']}"
    require(isinstance(response, dict) and response.get('jsonrpc') == '2.0'
            and type(response.get('id')) is int and response['id'] == req['id'],
            f'{context}: factory RPC response mismatch')
    if set(response) == {'jsonrpc', 'id', 'error'}:
        error = response['error']
        require(isinstance(error, dict) and set(error) <= {'code', 'message', 'data'}
                and type(error.get('code')) is int and isinstance(error.get('message'), str),
                f'{context}: factory RPC response mismatch')
        # A provider may echo its full endpoint in message or data.
        raise ValueError(f"{chain}: factory RPC error code {error['code']}")
    require(set(response) == {'jsonrpc', 'id', 'result'}, f'{context}: factory RPC response mismatch')
    proof = response['result']
    require(isinstance(proof, dict) and isinstance(proof.get('address'), str)
            and proof['address'].lower() == address and isinstance(proof.get('storageProof'), list),
            f'{context}: wrong factory account')
    entries = {}
    for slot in proof['storageProof']:
        require(isinstance(slot, dict) and isinstance(slot.get('key'), str)
                and re.fullmatch('0x[0-9a-fA-F]{1,64}', slot['key']), f'{context}: invalid mapping slot')
        key = f"0x{int(slot['key'], 16):064x}"
        require(key not in entries and key in keys, f'{context}: duplicate or unrelated mapping slot')
        entries[key] = slot
    require(len(entries) == len(keys), f'{context}: missing mapping slot')
    return dict(proof, storageProof=[entries[key] for key in keys])


def split_response(group, response):
    req = group['request']
    proof = checked_proof(group['chain_key'], req, response)
    anchor = req['params'][2]
    return [dict(archive_id=name, block_hash=anchor['blockHash'],
                 proof=dict(proof, storageProof=proof['storageProof'][2*i:2*i+2]))
            for i, name in enumerate(group['archive_ids'])]


def encode(value):
    return (json.dumps(value, indent=2, allow_nan=False) + '\n').encode()


def fetch_response(context, endpoint, req):
    # Only emit the derived wire ID and bounded status. Even exception reasons
    # and redirect errors can include a provider URL or echoed request data.
    try:
        status, raw, final_url = request(endpoint, encode(req), MAX_BYTES)
    except HTTPError as error:
        with error:
            status = error.code
    except (OSError, HTTPException) as error:
        cause = error.reason if isinstance(error, URLError) else error
        reason = 'timeout' if isinstance(cause, TimeoutError) else 'connection failed'
        raise ValueError(f'{context}: {reason}') from None
    except ValueError:
        raise ValueError(f'{context}: request validation failed') from None
    else:
        if status == 200:
            return raw, final_url
    label = f'HTTP {status}' if type(status) is int and 100 <= status <= 599 else 'invalid HTTP status'
    raise ValueError(f'{context}: {label}')


def collect_group(group, local, endpoints, out):
    chain = group['chain_key']
    account, slots, source = None, [], None
    for req in group.get('wire_requests', [group['request']]):
        key = req['id']
        context = f'{chain}: factory wire id {key}'
        if key in local:
            with local[key].open('rb') as stream:
                raw = stream.read(MAX_BYTES + 1)
            require(len(raw) <= MAX_BYTES, 'factory response size limit')
        else:
            raw, final_url = fetch_response(context, os.environ[endpoints[chain]], req)
            require(source is None or source == final_url, f'{context}: factory response source changed')
            source = final_url
        try:
            response = parse_json(raw)
        except (ValueError, RecursionError):
            raise ValueError(f'{context}: invalid factory response JSON') from None
        proof = checked_proof(chain, req, response)
        if account is None:
            account = proof
        else:
            require(dict(proof, storageProof=[]) == dict(account, storageProof=[]),
                    f'{context}: inconsistent factory account proofs')
        slots.extend(proof['storageProof'])
        write_new(out / 'responses' / f'{key}.json', raw)
    # Validate the assembled key set and split only against the original hash.
    return split_response(group, dict(jsonrpc='2.0', id=group['request']['id'],
                                      result=dict(account, storageProof=slots)))


def main(argv=None):
    cli = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    cli.add_argument('--from-archives', action='store_true', help='Use pinned V2 archives without process reports')
    cli.add_argument('reports', type=Path, nargs='?')
    cli.add_argument('output', type=Path)
    cli.add_argument('--responses', type=Path, help='Directory of <request id>.json RPC responses')
    cli.add_argument('--rpc', action='append', nargs=2, metavar=('CHAIN_KEY', 'HTTPS_URL_ENV'))
    cli.add_argument('--single-slot', action='append', default=[], metavar='CHAIN_KEY',
                     help='Request one proof per factory mapping slot on this chain')
    cli.add_argument('--by-number', action='append', default=[], metavar='CHAIN_KEY',
                     help='Use the pinned archive height on the wire, still verify the original state root')
    cli.add_argument('--partial', action='store_true', help='Allow a nonempty verified subset')
    args = cli.parse_args(argv)
    if args.from_archives != (args.reports is None):
        cli.error('provide either REPORTS OUTPUT or --from-archives OUTPUT')
    endpoints = dict(args.rpc or [])
    require(len(endpoints) == len(args.rpc or []) and set(endpoints) <= set(CHAINS.values())
            and all(os.environ.get(env) for env in endpoints.values()), 'invalid chain or missing endpoint')
    if args.responses:
        require(args.responses.is_dir(), 'missing responses directory')
    out = args.output
    out.mkdir(parents=True)
    fields = generate_fields(args.reports, out / ('archive-fields.json' if args.from_archives else 'parser-fields.json'))
    groups = requests_for(fields)
    for selection in (args.single_slot, args.by_number):
        require(len(selection) == len(set(selection)) and set(selection) <= {g['chain_key'] for g in groups},
                'unknown or duplicate factory transport chain')
    for group in groups:
        chain = group['chain_key']
        if chain in args.single_slot or chain in args.by_number:
            group['wire_requests'] = transport_requests(group, chain in args.single_slot, chain in args.by_number)
    write_new(out / 'requests.json', encode(dict(groups=groups)))
    local = {}
    if args.responses:
        files = {path.name: path for path in args.responses.iterdir() if re.fullmatch(r'[0-9]+\.json', path.name)}
        for group in groups:
            ids = [req['id'] for req in group.get('wire_requests', [group['request']])]
            if any(f'{key}.json' in files for key in ids):
                require(group['chain_key'] not in endpoints, 'duplicate factory response source')
                for key in ids:
                    path = files.pop(f'{key}.json', None)
                    require(path is not None and path.is_file(), 'incomplete factory response group')
                    local[key] = path
        require(not files, 'unexpected factory response file')
    rows, missing = [], []
    for group in groups:
        first = group.get('wire_requests', [group['request']])[0]
        if first['id'] not in local and group['chain_key'] not in endpoints:
            missing.extend(group['archive_ids'])
            continue
        rows.extend(collect_group(group, local, endpoints, out))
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
