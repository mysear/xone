#!/usr/bin/env python3
"""Exercise the BSC Pancake V2 owner at a new finalized block, separate from the fixed grid."""
import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import secrets

from configuration import config_for
from current_v2_evidence import require, sha
from r02_public_factory_process import CASES, free_port, read_http, start, stop, wait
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


def _events(block, swaps):
    pair = CASE.static_pool
    trades, syncs = [], []
    for swap in swaps:
        tx, index = swap['tx_index'], swap['log_index']
        require(index > 0, 'BSC_RECENT_SYNC_ORDER')
        prefix = f"{CASE.chain}/{block['hash']}/{tx}/"
        common = dict(tx_hash=swap['tx_hash'], tx_index=tx, pool_id=pair['id'],
                      token0=pair['token0'], token1=pair['token1'])
        trades.append(dict(common, event_id=prefix + str(index), log_index=index,
                           **{k: swap[k] for k in ('amount0_in', 'amount1_in', 'amount0_out', 'amount1_out')}))
        syncs.append(dict(common, event_id=prefix + str(index - 1), log_index=index - 1,
                          amount_unit='token-atom', kind='SYNC', amount0=swap['reserve0'], amount1=swap['reserve1']))
    return trades, syncs


def validate_window(views, transitions, units):
    require(len(views) == 4 and len({v['view'] for v in views}) == 4
            and len({r['quote']['quoteId'] for v in views for r in v['rows']}) == 16
            and len(transitions) == len(units) == 2, 'BSC_RECENT_WINDOW')
    require(transitions[0]['swaps'] and transitions[0]['changed'] is True, 'BSC_RECENT_ACTIVITY')
    for old, new, change, unit in zip(views[:2], views[1:3], transitions, units, strict=True):
        before, after = (v['snapshot']['reference'] for v in (old, new))
        block = after['block']
        require(after == dict(before, block=block, journal_seq=before['journal_seq'] + 1)
                and block['parent_hash'] == before['block']['hash']
                and block['number_or_slot'] == before['block']['number_or_slot'] + 1, 'BSC_RECENT_SUCCESSOR')
        facts = unit['normalized_facts']
        require(unit['kind'] == 'BLOCK_COMMIT' and unit['reference'] == after
                and unit['pools'] == new['snapshot']['pools'] and facts['schema_version'] == 1
                and not facts['reverted_blocks'] and len(facts['blocks']) == 1, 'BSC_RECENT_COMMIT')
        projected, = facts['blocks']
        trades, syncs = _events(block, change['swaps'])
        decoder = 'evm-v2-swap/2' + ('+pair-liquidity/1' if syncs else '')
        require(facts['decoder_version'] == decoder and projected['block'] == block
                and projected['swaps'] == trades and projected.get('liquidity', []) == syncs, 'BSC_RECENT_EVENTS')
    validate_restart(*views[-2:])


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


def run(parser_bin, router_bin, out, archive, digest, *, window=False):
    from bsc_recent_quotes import transition
    from bsc_recent_rpc import RecentRPC
    binaries = [parser_bin, router_bin]
    hashes = [sha(p.read_bytes()) for p in binaries]
    rpc = RecentRPC(archive, digest, window=window)
    views, units, transitions = [], [], []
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
        for block in rpc.blocks:
            if views:
                rpc.advance()
            current = observe(owner, parser, consumer, router, token, block)
            if views:
                previous = views[-1]
                seq = previous['snapshot']['reference']['journal_seq']
                journal = read_http(parser + PREFIX + '/journal?after=' + str(seq), token)
                require(journal['status'] == 200 and len(journal['body']) == 1, 'BSC_RECENT_JOURNAL')
                units.append(journal['body'][0])
                transitions.append(transition(previous, current, rpc.receipts(block)))
            views.append(current)
        first = views[-1]
        require(owner.poll() is None, 'BSC_RECENT_OWNER_EXIT')
        stop(owner)
        wait(consumer, router + '/v1/quote-options', token,
             lambda s: any(c['chainKey'] == CASE.chain and not c['ready'] for c in s['chains']), timeout=30)
        withdrawn = rejected_quotes(dict(baseline=first['snapshot'], rows=[(r['request'], None)
                                                                         for r in first['rows']]), router, token)
        restored = start(stack, 'chain-parser-go', cfg, out / 'parser', parser_bin)
        second = observe(restored, parser, consumer, router, token, rpc.block)
        views.append(second)
        if window:
            validate_window(views, transitions, units)
        else:
            validate_restart(first, second)
        require(owner.pid != restored.pid and restored.poll() is None and consumer.poll() is None,
                'BSC_RECENT_PROCESSES')
    require(hashes == [sha(p.read_bytes()) for p in binaries], 'BSC_RECENT_BINARY_CHANGED')
    extra = dict(transitions=transitions, units=units) if window else {}
    return dict(case='bsc-recent-pancake-v2' + ('-window' if window else ''), passed=True, archive_sha256=rpc.finish(),
                parser_sha256=hashes[0], router_sha256=hashes[1], parser_pids=[owner.pid, restored.pid],
                router_pid=consumer.pid, views=views, withdrawn=withdrawn, **extra)


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    for name in ('parser-bin', 'router-bin', 'out', 'archive'):
        cli.add_argument('--' + name, type=Path, required=True)
    cli.add_argument('--sha256', help='verify and replay a retained RPC archive without network access')
    cli.add_argument('--window', action='store_true', help='follow three consecutive blocks around an active swap')
    args = cli.parse_args()
    out = args.out.resolve()
    out.mkdir(mode=0o700, parents=True, exist_ok=False)
    report = run(args.parser_bin.resolve(), args.router_bin.resolve(), out, args.archive, args.sha256, window=args.window)
    with (out / 'report.json').open('x') as stream:
        json.dump(report, stream, sort_keys=True)
    print('archive SHA256', report['archive_sha256'])


if __name__ == '__main__':
    main()
