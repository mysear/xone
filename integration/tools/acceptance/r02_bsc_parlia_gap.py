#!/usr/bin/env python3
"""Verify BSC Parser restart, signed head rotation and offline-window backfill."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from dataclasses import replace
import json
from pathlib import Path
import secrets
import subprocess
import tempfile

from configuration import config_for
from public_rpc_smoke import rpc
from r01_public_catalog import require
from r01_public_catalog_evm_process import free_port
from r02_public_factory_process import (
    CASES, capture_rpc_batch, check_exact_out, exact_in, prefetch_receipts,
    proxy, quote, rpc_request_key, start, stop, wait,
)


OLD_ANCHOR, NEW_ANCHOR = 136535000, 136536000
OLD_HEAD, NEW_HEAD = 136537158, 136537166
PUBLICNODE = 'https://bsc-rpc.publicnode.com'


def signed_windows(directory, sources, verifier):
    def read(endpoint, heights):
        rows = capture_rpc_batch(endpoint, [
            ('eth_getBlockByNumber', [hex(height), False]) for height in heights
        ])
        require([int(row['number'], 16) for row in rows] == list(heights),
                'PARLIA_HEADER_CAPTURE_HEIGHT')
        return rows

    def batch(first):
        heights = range(first, min(first + 10, NEW_HEAD + 3))
        for endpoint in (PUBLICNODE, *sources):
            try:
                return read(endpoint, heights)
            except ValueError:
                continue
        raise RuntimeError(f'PARLIA_HEADER_CAPTURE_FAILED at {first}')

    with ThreadPoolExecutor(max_workers=3) as workers:
        witnesses = list(workers.map(lambda endpoint: read(endpoint, (OLD_ANCHOR, NEW_ANCHOR)),
                                     (*sources, PUBLICNODE)))
        anchors = [row['hash'] for row in witnesses[0]]
        require(all([row['hash'] for row in witness] == anchors for witness in witnesses),
                'PARLIA_TRUST_ANCHOR_DISAGREEMENT')
        headers = [row for group in workers.map(batch, range(OLD_ANCHOR, NEW_HEAD + 3, 10))
                   for row in group]

    def prove(name, anchor_height, head, anchor_hash, previous=()):
        path = directory / f'{name}.ndjson'
        selected = headers[anchor_height - OLD_ANCHOR:head + 3 - OLD_ANCHOR]
        path.write_text(''.join(json.dumps(row, separators=(',', ':')) + '\n' for row in selected))
        config = dict(anchor_hash=anchor_hash, proof_file=str(path))
        result = subprocess.check_output([str(verifier), '--headers', str(path),
                                          '--anchor', anchor_hash, *previous], timeout=30)
        ref = headers[head - OLD_ANCHOR]
        require(json.loads(result)['finalized'] == dict(height=head, hash=ref['hash']),
                'PARLIA_HEAD_NOT_FINALIZED')
        return config, ref

    old, old_ref = prove('old', OLD_ANCHOR, OLD_HEAD, anchors[0])
    new, new_ref = prove('new', NEW_ANCHOR, NEW_HEAD, anchors[1],
                         ('--previous-headers', old['proof_file'], '--previous-anchor', anchors[0]))
    return old, old_ref, new, new_ref


def reference_reserves(case, block_hash):
    params = [dict(to=case.static_pool['id'], data='0x0902f1ac'),
              dict(blockHash=block_hash, requireCanonical=True)]
    rows = [rpc(endpoint, 'eth_call', params) for endpoint in case.sources]
    require(len(rows[0]) == 194 and rows[0] == rows[1], 'PARLIA_RESERVE_DISAGREEMENT')
    return int(rows[0][2:66], 16), int(rows[0][66:130], 16)


def check_quotes(router, token, case, snapshot, reserves):
    pool = case.static_pool
    multiplier = pool['fee_denominator'] - pool['fee_numerator']
    amount = 10**18
    checks = []
    for sell, buy, reserve_in, reserve_out in (
        (pool['token0'], pool['token1'], *reserves),
        (pool['token1'], pool['token0'], *reversed(reserves)),
    ):
        output = amount * multiplier * reserve_out // (reserve_in * pool['fee_denominator'] + amount * multiplier)
        require(0 < output < reserve_out, 'PARLIA_REFERENCE_OUTPUT')
        divisor = (reserve_out - output) * multiplier
        required = (reserve_in * pool['fee_denominator'] * output + divisor - 1) // divisor
        response = quote(router, token, case, sell, buy, str(amount), str(output), [pool['id']])
        require(response['snapshotRef'] == snapshot, 'PARLIA_QUOTE_SNAPSHOT')
        checks.append((sell, buy, (required, output), [pool['id']]))
    check_exact_out(router, token, case, snapshot, checks)


def run(directory, parser_binary, router_binary, verifier):
    case = CASES['bsc-v3-recovery']
    old, old_ref, new, new_ref = signed_windows(directory, case.sources, verifier)
    old_reserves = reference_reserves(case, old_ref['hash'])
    new_reserves = reference_reserves(case, new_ref['hash'])
    recorded = prefetch_receipts(replace(case, probe_height=OLD_HEAD, quote_height=NEW_HEAD))
    for responses in recorded.values():
        # Supply the captured receipt set as a block response. The Parser
        # verifies the body and receipt commitments from both sources.
        for block_height in range(OLD_HEAD, NEW_HEAD + 1):
            block = responses[rpc_request_key('eth_getBlockByNumber', [hex(block_height), False])]
            receipts = [responses[rpc_request_key('eth_getTransactionReceipt', [tx])]
                        for tx in block['transactions']]
            responses[rpc_request_key('eth_getBlockReceipts', [block['hash']])] = receipts
        # This bounded archive starts at OLD_HEAD. Block one stays unavailable
        # so the worker can retry the previous gap and process the outage range.
        responses[rpc_request_key('eth_getBlockByNumber', ['0x1', False])] = None
    token = secrets.token_urlsafe(32)
    parser_port, router_port = free_port(), free_port()
    parser, router = f'http://127.0.0.1:{parser_port}', f'http://127.0.0.1:{router_port}'
    source_status = f'{parser}/internal/chains/{case.chain}/source-status'
    quote_options = f'{router}/v1/quote-options'
    base = dict(key=case.chain, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=case.genesis, confirmation_tag='finalized', auto_reorg_window=8)

    def scope(snapshot):
        return next((chain for chain in snapshot['chains'] if chain['chainKey'] == case.chain), {})

    def ready(snapshot, head, block):
        chain = scope(snapshot)
        return (chain.get('ready') and chain['snapshotRef']['block']['number_or_slot'] == head
                and chain['snapshotRef']['block']['hash'] == block['hash']
                and {pool['poolId'] for pool in chain['pools'] if pool['available']} == {case.static_pool['id']})

    height = OLD_HEAD
    with ExitStack() as stack:
        readers = [proxy(stack, endpoint, lambda: height, recorded[endpoint]) for endpoint in case.sources]
        parser_config = config_for('chain-parser-go', directory / 'parser', token, parser_port)
        parser_config['history']['enabled'] = False
        parser_config['journal'].update(poll_interval_ms=4000, request_timeout_ms=30000)
        parser_config['chains'] = [dict(base, rpc_urls=readers, pools=[case.static_pool],
                                       block_integrity='known-evm-native-commitments-v2',
                                       receipts_mode='bulk-auto', parlia_finality=old,
                                       native_proof=dict(max_bytes=64 << 20, max_headers=64,
                                                         max_window_blocks=16, max_transactions=4096,
                                                         max_lookahead=32))]
        owner = start(stack, 'chain-parser-go', parser_config, directory / 'parser', parser_binary)
        router_config = config_for('dex-router', directory / 'router', token, router_port)
        router_config['chains'] = [dict(base, rpc_urls=[], pools=[])]
        router_config['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        replica = start(stack, 'dex-router', router_config, directory / 'router', router_binary)
        before = scope(wait(replica, quote_options, token,
                            lambda result: ready(result, OLD_HEAD, old_ref)))['snapshotRef']
        check_quotes(router, token, case, before, old_reserves)
        stop(owner)
        wait(replica, quote_options, token, lambda result: not scope(result).get('ready'), timeout=30)
        absent = exact_in(router, token, case, case.static_pool['token0'], case.static_pool['token1'], str(10**18), 1)
        require(absent['status'] == 503 and absent['body']['error'] == 'CHAIN_NOT_READY',
                'PARLIA_QUOTE_SERVED_DURING_OUTAGE')

        height = NEW_HEAD
        parser_config['history']['enabled'] = True
        parser_config['chains'][0]['parlia_finality'] = new
        owner = start(stack, 'chain-parser-go', parser_config, directory / 'parser', parser_binary)
        after = scope(wait(replica, quote_options, token,
                           lambda result: ready(result, NEW_HEAD, new_ref)))['snapshotRef']
        require(after['online_generation'] > before['online_generation']
                and after['journal_seq'] > before['journal_seq'], 'PARLIA_REUSED_OWNER_FENCE')
        check_quotes(router, token, case, after, new_reserves)

        def outage_covered(result):
            covered = (result.get('history', {}).get('Queue', {}).get('Covered') or [])
            return any(item['from'] == OLD_HEAD + 1 and item['to'] == NEW_HEAD - 1 for item in covered)

        history = wait(owner, source_status, token, outage_covered, timeout=180)['history']['Queue']
        still_ready = scope(wait(replica, quote_options, token,
                                 lambda result: ready(result, NEW_HEAD, new_ref)))['snapshotRef']
        require(still_ready == after, 'PARLIA_HISTORY_CHANGED_ONLINE_SNAPSHOT')
        check_quotes(router, token, case, still_ready, new_reserves)
        print(json.dumps(dict(old=before, recovered=after, covered=history['Covered'],
                              fact_blocks=history['FactBlocks'])), flush=True)


if __name__ == '__main__':
    arguments = argparse.ArgumentParser(description=__doc__)
    for binary in ('parser', 'router', 'verifier'):
        arguments.add_argument(f'--{binary}-bin', type=Path, required=True)
    options = arguments.parse_args()
    with tempfile.TemporaryDirectory(prefix='xone-bsc-parlia-gap-') as workspace:
        run(Path(workspace), options.parser_bin.resolve(), options.router_bin.resolve(),
            options.verifier_bin.resolve())
