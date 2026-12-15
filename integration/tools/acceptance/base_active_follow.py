#!/usr/bin/env python3
"""Replay a static Base Slipstream pool through a live owner and one Router."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import secrets
import threading

from configuration import config_for
from current_v2_evidence import require, sha
from grid_parity import parse_json
from r02_public_factory_process import (
    SLIPSTREAM_SWAP, factory_archive_digest, free_port, proxy, read_http,
    slipstream_receipt_swaps, start, stop, wait,
)
from slipstream_history_window import (
    ACTIVE, ACTIVE_HEIGHT, READ_ONLY_METHODS, SLIPSTREAM_PROTOCOL, audit_state, block_ref, header_at,
    read_rpc_cache, slipstream_pool, verify_follow, wait_for_snapshot,
)
from slipstream_parser_pool_witness import VOTER_RUNTIME_SHA256


RPC = ('https://mainnet.base.org', 'https://base.gateway.tenderly.co')
PROOF = 'https://base-mainnet.g.alchemy.com/public'
RPC_SHA = '57a854adcac39261fb74ddbe54ecd0ca386d8c228f306aae88d4c98e0cccd922'
LOG_SHA = '25f48caa768e98f5ddde4f03517df06967e105484abf1ee4dffe298e0810539b'
WITNESSES = ('https://rpc.sentio.xyz/base', 'https://docs-demo.base-mainnet.quiknode.pro/')
WITNESS_SHA = 'c04e4cde43f25e78d38edf4609b208a47c47fa046cf0260475a67806249ca875'
CASE = ACTIVE.case


def inputs(directory):
    archive = directory / 'recorded-rpc.json.gz'
    require(factory_archive_digest(archive) == RPC_SHA, 'BASE_ACTIVE_RPC_DIGEST')
    recorded = read_rpc_cache(archive, 128 << 20)
    require(factory_archive_digest(archive) == RPC_SHA and recorded.keys() == {*RPC, PROOF},
            'BASE_ACTIVE_RPC_SOURCE')
    with (directory / 'swap-Sentio.json').open('rb') as stream:
        raw = stream.read(1 << 20)
        require(not stream.read(1) and sha(raw) == LOG_SHA, 'BASE_ACTIVE_LOG_DIGEST')
    # Static pool admission begins at the first pinned block, without a discovery probe.
    blocks = []
    for n, expected in enumerate(ACTIVE.current_hashes, ACTIVE_HEIGHT):
        left, right = (block_ref(header_at(recorded[s], n)) for s in RPC)
        require(left == right and left['number_or_slot'] == n and left['hash'] == expected
                and (not blocks or left['parent_hash'] == blocks[-1]['hash']), 'BASE_ACTIVE_HEADERS')
        blocks.append(left)
    return recorded, blocks, parse_json(raw)['response']['result']


def static_pool():
    f = CASE.factory
    fees = f['slipstream']
    return dict(id=CASE.new_pool, protocol=SLIPSTREAM_PROTOCOL, token0=CASE.new_token,
                token1=CASE.base_token, fee_numerator=0, fee_denominator=1000000,
                slipstream_context=dict(
                    expected_code_sha256=f['pool_code_sha256'], expected_implementation=f['pool_implementation'],
                    expected_implementation_code_sha256=f['pool_implementation_code_sha256'],
                    expected_factory=f['address'], expected_factory_code_sha256=f['factory_code_sha256'],
                    expected_voter=fees['voter'], expected_voter_code_sha256=VOTER_RUNTIME_SHA256,
                    expected_token0_code_sha256=fees['token_code_sha256'][CASE.new_token],
                    expected_token1_code_sha256=fees['token_code_sha256'][CASE.base_token],
                    token_policy='standard', origins=fees['origins'], swap_fee_module=fees['swap_fee_module'],
                    unstaked_fee_module=fees['unstaked_fee_module'], tick_word_radius=0,
                    max_initialized_ticks=f['max_initialized_ticks'], max_steps=f['max_steps'],
                    max_observations=fees['max_observations']))


def verify_logs(logs, unit):
    block = unit['reference']['block']
    matched = [r for r in logs if int(r['blockNumber'], 16) == block['number_or_slot']]
    require(all(log['blockHash'] == block['hash'] and log['address'] == CASE.new_pool
                and log['topics'][0] == SLIPSTREAM_SWAP and log['removed'] is False for log in matched),
            'BASE_ACTIVE_LOG_IDENTITY')
    swaps = unit['normalized_facts']['blocks'][0]['swaps']
    require(slipstream_receipt_swaps(matched, CASE, block) == swaps, 'BASE_ACTIVE_LOG_SWAPS')


def verify_restart(previous, current):
    before, after = previous['reference'], current['reference']
    require(after['block'] == before['block'] and after['scope_hash'] == before['scope_hash']
            and after['canonical_epoch'] == before['canonical_epoch']
            and after['online_generation'] > before['online_generation']
            and after['journal_seq'] > before['journal_seq'] and current['pools'] == previous['pools'],
            'BASE_ACTIVE_RESTART')


def run(directory, out, parser_bin, router_bin, *, cross_ticks=False):
    from base_active_quotes import check_snapshot, check_unavailable
    rows_per_view = 16 if cross_ticks else 4

    recorded, blocks, logs = inputs(directory)
    missed = threading.Event()
    token, port, router_port = secrets.token_hex(32), free_port(), free_port()
    owner, router = f'http://127.0.0.1:{port}', f'http://127.0.0.1:{router_port}'
    prefix = '/internal/chains/' + CASE.chain
    base = dict(key=CASE.chain, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=CASE.genesis, confirmation_tag='finalized', auto_reorg_window=8)
    views, units = [], []
    binaries = [parser_bin, router_bin]
    digests = [sha(path.read_bytes()) for path in binaries]
    height = ACTIVE_HEIGHT
    with ExitStack() as stack:
        urls = [proxy(stack, source, lambda: height, recorded[source], offline=True,
                      offline_miss=missed, allowed_methods=READ_ONLY_METHODS) for source in (*RPC, PROOF)]
        cfg = config_for('chain-parser-go', out / 'parser', token, port)
        cfg['history']['enabled'] = False
        cfg['journal'].update(poll_interval_ms=1000, request_timeout_ms=60000)
        cfg['chains'] = [dict(base, rpc_urls=urls[:2], pools=[static_pool()], slipstream_journal=True,
                              slipstream_state_proof=True, proof_rpc_url=urls[2], proof_rpc_storage_batch_size=256,
                              block_integrity='known-evm-native-commitments-v2', receipts_mode='bulk-auto',
                              native_proof=dict(max_bytes=64 << 20, max_headers=128, max_window_blocks=8,
                                                max_transactions=4096, max_lookahead=32),
                              rpc_retry=dict(max_attempts=2, base_backoff_ms=300, max_backoff_ms=1000,
                                             attempt_timeout_ms=9000))]
        child = start(stack, 'chain-parser-go', cfg, out / 'parser', parser_bin)
        initial_pid = child.pid
        routing = config_for('dex-router', out / 'router', token, router_port)
        routing['chains'] = [dict(base, rpc_urls=[], pools=[])]
        routing['journal'].update(source_urls=[owner], source_auth_tokens={owner: token})
        consumer = start(stack, 'dex-router', routing, out / 'router', router_bin)

        def observe(snapshot):
            ref = snapshot['reference']
            state = slipstream_pool(snapshot, ACTIVE)
            require(state['swap_fee_module']['kind'] == 'dynamic' and state['unstaked_fee_module']['kind'] == 'custom'
                    and len(state['observations']) == state['observation_cardinality_next']
                    and len(state['ticks']) == len(state['core']['ticks']), 'BASE_ACTIVE_STATE')
            status = wait(consumer, router + prefix + '/status', token,
                          lambda s: s['ready'] and s['snapshot_ref'] == ref, timeout=30)
            row = check_snapshot(snapshot, router, token, cross_ticks=cross_ticks)
            require(row['reference'] == ref and row['view'] == status['quote_view_id']
                    and status['scope_pool_count'] == 1 and row['view'] and len(row['rows']) == rows_per_view
                    and all(v['view'] != row['view'] for v in views), 'BASE_ACTIVE_QUOTE_VIEW')
            views.append(dict(row, pools=snapshot['pools']))
            print('checked', height, ref['journal_seq'], flush=True)

        previous = None
        for block in blocks:
            height = block['number_or_slot']
            snapshot = wait_for_snapshot(child, owner + prefix, token, block, {CASE.new_pool})
            if previous:
                ref = previous['reference']
                journal = read_http(owner + prefix + '/journal?after=' + str(ref['journal_seq']), token)
                unit, _ = verify_follow(ref, snapshot, journal, [recorded[s] for s in RPC], ACTIVE)
                verify_logs(logs, unit)
                units.append(unit)
            observe(snapshot)
            previous = snapshot
        stop(child)
        wait(consumer, router + '/v1/quote-options', token,
             lambda s: any(c['chainKey'] == CASE.chain and not c['ready'] for c in s['chains']), timeout=30)
        withdrawn = check_unavailable(previous, router, token, cross_ticks=cross_ticks)
        child = start(stack, 'chain-parser-go', cfg, out / 'parser', parser_bin)
        restored = wait_for_snapshot(child, owner + prefix, token, blocks[-1], {CASE.new_pool})
        verify_restart(previous, restored)
        observe(restored)
        require(child.pid != initial_pid and child.poll() is None and consumer.poll() is None
                and len(withdrawn) == rows_per_view, 'BASE_ACTIVE_PROCESSES')
    require(not missed.is_set() and digests == [sha(path.read_bytes()) for path in binaries],
            'BASE_ACTIVE_INPUTS_CHANGED_OR_MISSING')
    witness_sha, fields = audit_state(WITNESSES, restored, out, None, None, window=ACTIVE, active_evidence=directory)
    require(witness_sha == WITNESS_SHA, 'BASE_ACTIVE_WITNESS_DIGEST')
    case = 'base-active-static-cross-ticks' if cross_ticks else 'base-active-static-follow'
    return dict(passed=True, case=case, rpc_sha256=RPC_SHA, sentio_sha256=LOG_SHA,
                witness_sha256=witness_sha, witness_fields=fields,
                parser_sha256=digests[0], router_sha256=digests[1], parser_pids=[initial_pid, child.pid],
                router_pid=consumer.pid, views=views, units=units, withdrawn=withdrawn)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ('replay-directory', 'parser-bin', 'router-bin', 'out'):
        cli.add_argument('--' + name, type=Path, required=True)
    cli.add_argument('--cross-ticks', action='store_true',
                     help='check first-tick boundaries and three-tick swaps on each published view')
    args = cli.parse_args()
    out = args.out.resolve()
    out.mkdir(mode=0o700)
    report = run(args.replay_directory, out, args.parser_bin.resolve(strict=True), args.router_bin.resolve(strict=True),
                 cross_ticks=args.cross_ticks)
    (out / 'report.json').write_text(json.dumps(report, separators=(',', ':')) + '\n')


if __name__ == '__main__':
    main()
