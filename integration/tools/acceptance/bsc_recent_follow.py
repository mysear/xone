#!/usr/bin/env python3
"""Exercise the BSC Pancake V2 owner at a new finalized block, separate from the fixed grid."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import secrets

from configuration import config_for
from current_v2_evidence import require, sha
from r02_public_factory_process import CASES, free_port, start, stop, wait
from shared_evm_replay import rejected_quotes


CASE = CASES['bsc-single-source']
PREFIX = '/internal/chains/' + CASE.chain
CHAIN = dict(key=CASE.chain, owner_service='chain-parser-go', assignment_version=1,
             genesis_hash=CASE.genesis, confirmation_tag='finalized', auto_reorg_window=128)


def parser_chain(urls):
    require(len(urls) == len(set(urls)) == 2, 'BSC_RECENT_SOURCES')
    return dict(CHAIN, rpc_urls=urls, pools=[CASE.static_pool], block_integrity='known-evm-native-commitments-v2',
                receipts_mode='bulk-auto', pancake_v2_state_proof=True, pancake_v2_swap_state=True,
                proof_rpc_url=urls[0],
                native_proof=dict(max_bytes=64 << 20, max_headers=64, max_transactions=4096,
                                  max_lookahead=32, max_window_blocks=16),
                rpc_retry=dict(max_attempts=2, base_backoff_ms=300, max_backoff_ms=1000, attempt_timeout_ms=30000))


def validate_snapshot(snapshot, block):
    ref = snapshot['reference']
    pool, = snapshot['pools']
    swap = pool['v2']['swap']
    require(ref['block'] == block and ref['owner_service'] == CHAIN['owner_service']
            and snapshot['source'] == 'CURRENT_CHAIN_STATE'
            and pool['pool_id'] == CASE.static_pool['id'] and pool['protocol'] == 'pancake-v2'
            and pool['chain_key'] == block['chain_key'] == CASE.chain
            and swap['bank_block_hash'] == block['hash'] and swap['bank_block_number'] == block['number_or_slot']
            and swap['bank_unix_timestamp'] * 1000 == block['timestamp_ms'] and swap['unlocked'] is True
            and swap['factory_code_sha256'] == CASE.factory['factory_code_sha256'], 'BSC_RECENT_BASELINE')


def validate_restart(first, second):
    before, after = (v['snapshot']['reference'] for v in (first, second))
    require(first['snapshot']['pools'] == second['snapshot']['pools']
            and all(before[k] == after[k] for k in ('block', 'scope_hash', 'canonical_epoch'))
            and after['online_generation'] > before['online_generation']
            and after['journal_seq'] > before['journal_seq'] and first['view'] != second['view'],
            'BSC_RECENT_RESTART')
    for old, new in zip(first['rows'], second['rows'], strict=True):
        require(old['request'] == new['request']
                and all(old['quote'][k] == new['quote'][k] for k in ('consumedIn', 'grossBuyAmount')),
                'BSC_RECENT_REPLAY_AMOUNT')
    require(len({row['quote']['quoteId'] for v in (first, second) for row in v['rows']}) == 8,
            'BSC_RECENT_QUOTE_IDS')


def observe(owner, parser, consumer, router, token, block):
    snapshot = wait(owner, parser + PREFIX + '/baseline', token, lambda s: s['reference']['block'] == block)
    validate_snapshot(snapshot, block)
    status = wait(consumer, router + PREFIX + '/status', token,
                  lambda s: s['ready'] and s['snapshot_ref'] == snapshot['reference'], timeout=30)
    from bsc_recent_quotes import check
    rows = check(snapshot, router, token)
    view = status['quote_view_id']
    require(status['scope_pool_count'] == 1 and view and len(rows) == 4
            and all(r['quote']['quoteViewId'] == view and r['quote']['snapshotRef'] == snapshot['reference']
                    for r in rows), 'BSC_RECENT_QUOTE_VIEW')
    print('checked', block['number_or_slot'], snapshot['reference']['journal_seq'], flush=True)
    return dict(snapshot=snapshot, rows=rows, view=view)


def run(parser_bin, router_bin, out, archive, digest):
    from bsc_recent_rpc import RecentRPC
    binaries = [parser_bin, router_bin]
    hashes = [sha(p.read_bytes()) for p in binaries]
    rpc = RecentRPC(archive, digest)
    token = secrets.token_hex(32)
    with ExitStack() as stack:
        cfg = config_for('chain-parser-go', out / 'parser', token, free_port())
        cfg['history']['enabled'] = False
        cfg['journal'].update(poll_interval_ms=1000, request_timeout_ms=60000)
        cfg['chains'] = [parser_chain(rpc.serve(stack))]
        parser = 'http://' + cfg['api']['listen']
        owner = start(stack, 'chain-parser-go', cfg, out / 'parser', parser_bin)
        routing = config_for('dex-router', out / 'router', token, free_port())
        routing['chains'] = [dict(CHAIN, rpc_urls=[], pools=[])]
        routing['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        router = 'http://' + routing['api']['listen']
        consumer = start(stack, 'dex-router', routing, out / 'router', router_bin)
        first = observe(owner, parser, consumer, router, token, rpc.block)
        require(owner.poll() is None, 'BSC_RECENT_OWNER_EXIT')
        stop(owner)
        wait(consumer, router + '/v1/quote-options', token,
             lambda s: any(c['chainKey'] == CASE.chain and not c['ready'] for c in s['chains']), timeout=30)
        withdrawn = rejected_quotes(dict(baseline=first['snapshot'], rows=[(r['request'], None)
                                                                         for r in first['rows']]), router, token)
        restored = start(stack, 'chain-parser-go', cfg, out / 'parser', parser_bin)
        second = observe(restored, parser, consumer, router, token, rpc.block)
        validate_restart(first, second)
        require(owner.pid != restored.pid and restored.poll() is None and consumer.poll() is None,
                'BSC_RECENT_PROCESSES')
    require(hashes == [sha(p.read_bytes()) for p in binaries], 'BSC_RECENT_BINARY_CHANGED')
    return dict(case='bsc-recent-pancake-v2', passed=True, archive_sha256=rpc.finish(),
                parser_sha256=hashes[0], router_sha256=hashes[1], parser_pids=[owner.pid, restored.pid],
                router_pid=consumer.pid, views=[first, second], withdrawn=withdrawn)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ('parser-bin', 'router-bin', 'out', 'archive'):
        cli.add_argument('--' + name, type=Path, required=True)
    cli.add_argument('--sha256', help='verify and replay a retained RPC archive without network access')
    args = cli.parse_args()
    out = args.out.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    report = run(args.parser_bin.resolve(), args.router_bin.resolve(), out, args.archive, args.sha256)
    with (out / 'report.json').open('x') as stream:
        json.dump(report, stream, sort_keys=True)
    print('archive SHA256', report['archive_sha256'])


if __name__ == '__main__':
    main()
