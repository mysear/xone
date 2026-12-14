#!/usr/bin/env python3
"""Run the five incomplete fixed-window pairs through normal Go and Rust binaries.

Only code, calls and proofs cross the local RPC boundary. The historical report
is an independent comparison, never a baseline injected into the new parser.
"""
import argparse
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import time

from grid_parser_rpc import GridRPC
from grid_parity import fixed_input_digest, read
from r01_fixed_evm_replay import ARCHIVES, BASE, DEPLOYMENTS, NORMAL, TOOLS, invoke, unpack
from r01_public_catalog import ROOT, json_blob, load_json, require, sha256
from r01_public_catalog_capture import write_new
from r01_public_catalog_evm_normal import prepare, validate_cache, validate_probe
from r01_public_catalog_evm_process import read_http, run


# Reports contain per-run paths and timing. Pin the original inputs and
# capture bytes across runs, then bind the full report digest within a run.
# The BSC capture embeds the current replay directory; pin its probe instead.
CAPTURES = {
    'base-aerodrome-v2': '941270fcec1f3c4e9eb3e1db24eac1fb09ea7c72a7b2b1fcce68e33e2ed4a1f4',
    'optimism-velodrome-v2': '39b1b8729a1de7508c230c8e0a1fdd4fb4185afa11477a3b4c7957b00849cef8',
    'ethereum-uniswap-v2': '2d327c513bf1ad6eead9e98f15943a2fa3423756835e9a8d910467d4d1e303d1',
    'ethereum-uniswap-v2-dai-weth': '438b3daf225eaf9df1c63d70db9e2d5933108b212a2880959559a07e4d5a9153',
    'bsc-pancake-v2': None,
}


def original_reports(reports):
    originals = {}
    for name, pin in CAPTURES.items():
        original, digest = read(reports / name / 'report.json')
        fixed_input_digest(name, original)
        entry = next(item for item in DEPLOYMENTS if item.name == name)
        block = original['parser_baseline']['body']['reference']['block']
        require(original['fixed_H']['hash'] == block['hash']
                and original['fixed_H']['height'] == block['number_or_slot'] == entry.height
                and original['original_VM_recipient_delta'] == entry.amount
                and original['normal_parser_router_quote_observed'] is True
                and original['pool_gross_equals_original_VM_recipient_delta'] is True
                and original['network_requests_during_process_replay'] == 0
                and original['unrecorded_rpc_requests'] == [], 'GRID_PROCESS_ORIGINAL:' + name)
        capture = original['capture']
        if pin is not None:
            require(capture['sha256'] == pin and ROOT / capture['path'] == NORMAL / entry.normal / 'capture.json',
                    'GRID_PROCESS_CAPTURE_PIN:' + name)
        else:
            require(Path(capture['path']).name == 'capture.json', 'GRID_PROCESS_CAPTURE_PIN:' + name)
        originals[name] = original, digest
    return originals


class GridReplay:
    def __init__(self, original, fields, digest):
        self.original = original
        self.fields = fields
        self.digest = digest

    def configure(self, chain, result):
        pool, = chain['pools']
        require(result['id'] == self.original['id'] and result['capture'] == self.original['capture']
                and result['fixed_H'] == self.original['fixed_H']
                and result['original_VM_reference'] == self.original['original_VM_reference']
                and pool['id'] == self.fields['pool'], 'GRID_PROCESS_CAPTURE')
        if chain['key'] in ('evm:8453', 'evm:10'):
            chain['op_stack_v2_raw_balances'] = True
        elif chain['key'] == 'evm:1':
            pool['protocol'] = 'uniswap-v2-complete'
        else:
            require(chain['key'] == 'evm:56', 'GRID_PROCESS_CHAIN')
            chain.update(block_integrity='known-evm-native-commitments-v2', receipts_mode='bulk-auto',
                         pancake_v2_state_proof=True, pancake_v2_swap_state=True,
                         native_proof=dict(max_bytes=64 << 20, max_headers=64, max_transactions=4096,
                                           max_lookahead=32, max_window_blocks=16))
        result.update(profile=pool['protocol'], original_report_sha256=self.fields['report_sha256'],
                      parser_fields_sha256=self.digest,
                      authority='Local fixed-block RPC replay via Go parser and Rust router; no live freshness claim')

    def probe(self, router, token, result):
        baseline = result['parser_baseline']['body']
        old = self.original['parser_baseline']['body']
        expected, = deepcopy(old['pools'])
        if 'stable' in expected:
            for field in ('raw_balance0', 'raw_balance1'):
                expected['stable'][field] = self.fields[field]
        else:
            expected['v2']['swap'] = self.fields['swap']
            if expected['protocol'] == 'uniswap-v2':
                expected.update(protocol='uniswap-v2-complete',
                                adapter_version='uniswap-v2/core-1.0.1-full-swap-1')
        require(baseline['pools'] == [expected] and baseline['source'] == 'CURRENT_CHAIN_STATE'
                and baseline['reference']['block'] == old['reference']['block']
                and baseline['history_gaps'] == old['history_gaps'], 'GRID_PROCESS_PARSER_OUTPUT')
        forward = result['quote_request']
        quote = result['quote']['body']
        require(forward == self.original['quote_request']
                and quote['snapshotRef'] == baseline['reference']
                and result['pool_gross_equals_original_VM_recipient_delta'], 'GRID_PROCESS_FORWARD')
        reverse = dict(forward, sellToken=forward['buyToken'], buyToken=forward['sellToken'],
                       sellAmount=quote['grossBuyAmount'])
        reply = read_http(router + '/v1/quote', token, reverse)
        result['process_reverse_exact_in'] = dict(request=reverse, reply=reply)
        require(reply['status'] == 200 and reply['body']['snapshotRef'] == baseline['reference']
                and reply['body']['quoteViewId'] == quote['quoteViewId'], 'GRID_PROCESS_REVERSE')
        result['process_exact_out'] = []
        for request, exact_in in ((forward, quote), (reverse, reply['body'])):
            out = dict(request, kind='EXACT_OUT', buyAmount=exact_in['grossBuyAmount'],
                       maxSellAmount=str(2**256 - 1), slippageBps=0)
            del out['sellAmount']
            response = read_http(router + '/v1/quote-exact-out', token, out)
            result['process_exact_out'].append(dict(request=out, reply=response))
            require(response['status'] == 200, 'GRID_PROCESS_EXACT_OUT')
            body = response['body']
            require(body['kind'] == 'EXACT_OUT' and body['snapshotRef'] == baseline['reference']
                    and body['quoteViewId'] == quote['quoteViewId'] and body['quoteId'] and body['planHash']
                    and body['grossBuyAmount'] == body['buyAmount'] == out['buyAmount']
                    and body['consumedIn'] == body['requiredSellAmount'] and body['refund'] == '0'
                    and int(body['requiredSellAmount']) > 0, 'GRID_PROCESS_EXACT_OUT_BINDING')


def restore_pancake_capture(original, checked, log):
    # Unlike the other four inputs, the BSC probe and its capture were built
    # by replay_deployment rather than unpacked. Rebuild from the same input
    # and require byte-identical references, including the original paths.
    name = original['id']
    entry = next(item for item in DEPLOYMENTS if item.name == name)
    source = NORMAL / entry.normal / entry.getter
    directory = (ROOT / original['capture']['path']).parent
    require(directory.resolve() == directory and directory.parent.parent == NORMAL
            and directory.name == name, 'GRID_PROCESS_CAPTURE_DIRECTORY')
    invoke(['node', TOOLS / 'r01_public_catalog_evm_readonly.cjs', source, checked], log, 180)
    actual = load_json(checked)
    validate_probe(actual)
    require(sha256(checked.read_bytes()) ==
            '2fb1366fc6968fba6e43deb7fed31140b1eea6960a0957202764d58cdd841600',
            'GRID_PROCESS_PANCAKE_PROBE')
    probe_path = directory.parent / (name + '-probe.json')
    if not probe_path.exists():
        write_new(probe_path, checked.read_bytes())
    require(probe_path.read_bytes() == checked.read_bytes(), 'GRID_PROCESS_PANCAKE_PROBE_CONFLICT')
    if not (directory / 'capture.json').exists():
        prepare(directory, probe_path)
    # json_blob checks the regenerated capture against the original report.
    return json_blob(ROOT, original['capture'])


def replay(original, report_sha, fields, digest, output, args):
    name = original['id']
    require(fields['report_sha256'] == report_sha
            and fields['block_hash'] == original['fixed_H']['hash'], 'GRID_PROCESS_ANCHOR')
    directory = (ROOT / original['capture']['path']).parent
    checked = output / (name + '-getter-recheck.json')
    log = output / (name + '-getter-recheck.log')
    if name == 'bsc-pancake-v2':
        capture = restore_pancake_capture(original, checked, log)
    else:
        capture = json_blob(ROOT, original['capture'])
        probe = json_blob(ROOT, capture['getter_execution'])
        invoke(['node', TOOLS / 'r01_public_catalog_evm_readonly.cjs', ROOT / probe['input']['path'], checked],
               log, 180)
    probe = json_blob(ROOT, capture['getter_execution'])
    require(capture['original_execution'] == original['original_VM_reference']
            and probe['anchor'] == original['fixed_H'], 'GRID_PROCESS_ORIGINAL_EXECUTION')
    validate_probe(probe)
    validate_cache(capture, probe)
    # Re-execute all original getters, not just the additional balance calls.
    actual = load_json(checked)
    validate_probe(actual)
    storage = actual.get('storage_reads', [])
    require(actual['calls'] == probe['calls'] and actual['anchor'] == probe['anchor']
            and storage == probe.get('storage_reads', []), 'GRID_PROCESS_GETTER_REPLAY')
    require(fields['missing'] == [], 'GRID_PROCESS_MISSING:' + json.dumps(fields['missing']))

    def factory(source, calls, refs):
        return GridRPC(source, calls, refs, directory, storage, original, fields)

    age = int(time.time() * 1000) - original['parser_baseline']['body']['reference']['block']['timestamp_ms']
    result = run(directory, output / name, args.timeout, args.parser, args.router, factory,
                 max(60000, age + 300000), grid_replay=GridReplay(original, fields, digest))
    require(not result.get('error'), result.get('error', 'GRID_PROCESS_ERROR'))
    require(result['normal_parser_router_quote_observed'] and len(result['process_exact_out']) == 2
            and result['rpc_trace'] and not result['unrecorded_rpc_requests']
            and result['process_exit_codes'] == [0, 0]
            and result['binary_source_changed'] == {'parser': False, 'router': False},
            'GRID_PROCESS_INCOMPLETE')


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('reports', type=Path)
    cli.add_argument('output', type=Path)
    cli.add_argument('--parser', '--parser-bin', type=Path, default=ROOT / 'chain-parser-go/bin/chain-parser-go')
    cli.add_argument('--router', '--router-bin', type=Path, default=ROOT / 'dex-router/target/debug/dex-router')
    cli.add_argument('--supplement', type=Path)
    cli.add_argument('--timeout', type=int, default=150)
    args = cli.parse_args()
    reports, output = args.reports.resolve(), args.output.resolve()
    require(output.is_relative_to(ROOT / 'integration/artifacts/local') and not output.exists(),
            'GRID_PROCESS_NEW_LOCAL_OUTPUT')
    require(1 <= args.timeout <= 180, 'GRID_PROCESS_TIMEOUT')
    for binary in (args.parser, args.router):
        require(binary.resolve().is_relative_to(ROOT) and binary.is_file() and os.access(binary, os.X_OK),
                'GRID_PROCESS_BINARY')
    originals = original_reports(reports)
    # Existing archive helper verifies SHA256 and refuses to replace any file.
    for filename in ('fixed-evm-2026-11-28.tar.gz', 'op-arbitrum-fixed-2026-11-28.tar.gz',
                     'base-v3-aerodrome-v2-63180533.tar.gz', 'ethereum-uniswap-26511767.tar.gz',
                     'ethereum-uniswap-normal-26511767.tar.gz', 'ethereum-dai-weth-26511767.tar.gz'):
        unpack(BASE / 'evidence' / filename, ARCHIVES[filename])
    output.mkdir(parents=True)
    path = output / 'parser-fields.json'
    command = ['node', TOOLS / 'grid_parser_fields.cjs', reports, path]
    if args.supplement:
        command.append(args.supplement.resolve())
    invoke(command, output / 'parser-fields.log', 300)
    data = path.read_bytes()
    digest = sha256(data)
    rows = json.loads(data)['rows']
    require(sorted(r['archive_id'] for r in rows) == sorted(originals), 'GRID_PROCESS_ROW_SET')
    cases = []
    for row in rows:
        name = row['archive_id']
        error = None
        try:
            replay(*originals[name], row, digest, output, args)
        except (ValueError, OSError, subprocess.SubprocessError) as exc:
            error = str(exc)
        report = output / name / 'report.json'
        cases.append(dict(id=name, passed=error is None, error=error,
                          report_sha256=sha256(report.read_bytes()) if report.exists() else None))
    require(sha256(path.read_bytes()) == digest, 'GRID_PROCESS_FIELDS_CHANGED')
    require(original_reports(reports) == originals, 'GRID_PROCESS_ORIGINAL_CHANGED')
    passed = all(c['passed'] for c in cases)
    manifest = dict(schema_version=1, passed=passed, cases=cases, parser_fields_sha256=digest)
    write_new(output / 'manifest.json', (json.dumps(manifest, indent=2) + '\n').encode())
    print(json.dumps(manifest))
    return 0 if passed else 1


if __name__ == '__main__':
    raise SystemExit(main())
