#!/usr/bin/env python3
"""Capture or replay historical Slipstream admission against a recent Base window."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import gzip
import hashlib
import json
from pathlib import Path
import re
import secrets
import threading
from urllib.parse import urlsplit

from configuration import config_for
from current_v2_evidence import provider_id, require
from launch_parser_windows import read_object
from parser_pool_witness import MAX_WITNESS_BUNDLE_BYTES, WitnessRPC, known_rpc_operator, read_endpoint, witness_call_limit
from public_rpc_smoke import rpc
from r02_public_factory_process import (
    CASES, PROBE_HEAD_STEP_SCHEDULE, SLIPSTREAM_DISCOVERY_TICK_SPACING, SLIPSTREAM_SWAP, check_probe_audit,
    ensure_scope, factory_receipt_logs, factory_rpc_archive, free_port, prefetch_evm_block, probe_archive_digests,
    probe_control_path, proxy, read_http, refresh_provider_at_head, rpc_request_key, slipstream_creation_facts,
    slipstream_receipt_swaps, start, stop, verify_probe_archive, wait,
)


NAME = 'slipstream-history-follow'
SCOPE = 'BASE_SLIPSTREAM_HISTORICAL_ADMISSION_WINDOW'
CASE = CASES['slipstream-swaps-follow']
SLIPSTREAM_PROTOCOL = 'aerodrome-slipstream-context'
READ_ONLY_METHODS = {
    'eth_blockNumber', 'eth_call', 'eth_chainId', 'eth_getBalance', 'eth_getBlockByHash', 'eth_getBlockByNumber',
    'eth_getBlockReceipts', 'eth_getCode', 'eth_getProof', 'eth_getStorageAt', 'eth_getTransactionReceipt',
}


def public_operator(endpoint):
    url = urlsplit(endpoint)
    require(url.scheme == 'https' and url.hostname and not (url.username or url.password or url.fragment or url.query),
            'SLIPSTREAM_HISTORY_PUBLIC_RPC')
    return known_rpc_operator(url.hostname.rstrip('.').lower())


def validate_sources(online, history, proof, witnesses):
    require(len(online) == len(history) == len(witnesses) == 2, 'SLIPSTREAM_HISTORY_SOURCE_COUNT')
    for group in (online, history, witnesses):
        require(len({public_operator(endpoint) for endpoint in group}) == 2, 'SLIPSTREAM_HISTORY_INDEPENDENT_RPCS')
    owner_operators = {public_operator(endpoint) for endpoint in (*online, *history, proof)}
    require(public_operator(proof) not in map(public_operator, online)
            and owner_operators.isdisjoint(map(public_operator, witnesses)), 'SLIPSTREAM_HISTORY_WITNESS_SOURCE')


def block_ref(header):
    return dict(chain_key=CASE.chain, number_or_slot=int(header['number'], 16), hash=header['hash'],
                parent_hash=header['parentHash'], timestamp_ms=int(header['timestamp'], 16) * 1000)


def header_at(source, height):
    return source[rpc_request_key('eth_getBlockByNumber', [hex(height), False])]


def capture_source(endpoint, heights, minimum_finalized):
    require(int(rpc(endpoint, 'eth_getBlockByNumber', ['finalized', False])['number'], 16) >= minimum_finalized,
            'SLIPSTREAM_HISTORY_UNFINALIZED_WINDOW')
    rows = {}
    for height in heights:
        rows.update(prefetch_evm_block(endpoint, height, True))
    return rows


def check_old_anchor(history):
    headers = [header_at(rows, CASE.creation_height) for rows in history]
    old = [block_ref(header) for header in headers]
    require(old[0] == old[1] and old[0]['hash'] == CASE.creation_hash and old[0]['parent_hash'] == CASE.probe_hash,
            'SLIPSTREAM_HISTORY_CREATION_ANCHOR')
    require(all(headers[0][key] == headers[1][key] for key in ('receiptsRoot', 'transactionsRoot', 'transactions')),
            'SLIPSTREAM_HISTORY_CREATION_COMMITMENTS')
    facts = [slipstream_creation_facts(CASE, old[0], rows) for rows in history]
    require(facts[0] == facts[1], 'SLIPSTREAM_HISTORY_CREATION_FACTS')
    return old[0], facts[0]


def check_old_factory_code(history, old):
    key = rpc_request_key('eth_getCode', [CASE.factory['address'], dict(blockHash=old['hash'], requireCanonical=True)])
    for source in history:
        code = source[key]
        require(isinstance(code, str) and re.fullmatch(r'0x(?:[0-9a-fA-F]{2})+', code)
                and hashlib.sha256(bytes.fromhex(code[2:])).hexdigest() == CASE.factory['factory_code_sha256'],
                'SLIPSTREAM_HISTORY_CREATION_FACTORY_CODE')


def check_current_anchors(online, height, anchored_hash):
    blocks = [block_ref(header_at(online[0], number)) for number in range(height, height + 3)]
    require(blocks[0]['hash'] == anchored_hash and blocks[0]['number_or_slot'] == height
            and all(block_ref(header_at(online[1], block['number_or_slot'])) == block for block in blocks)
            and all(current['parent_hash'] == previous['hash'] and current['number_or_slot'] == previous['number_or_slot'] + 1
                    for previous, current in zip(blocks, blocks[1:])), 'SLIPSTREAM_HISTORY_CURRENT_ANCESTRY')
    probe = block_ref(header_at(online[0], height - 1))
    require(probe == block_ref(header_at(online[1], height - 1)) and probe['hash'] == blocks[0]['parent_hash'],
            'SLIPSTREAM_HISTORY_PROBE_PARENT')
    return probe, blocks


def wait_for_snapshot(child, prefix, token, block, pool_ids):
    snapshot = wait(child, prefix + '/baseline', token, lambda row:
                    row['reference']['block'] == block and {pool['pool_id'] for pool in row['pools']} == pool_ids)
    require(snapshot['reference']['owner_service'] == 'chain-parser-go', 'SLIPSTREAM_HISTORY_OWNER')
    return snapshot


def slipstream_pool(snapshot):
    pool, = [pool for pool in snapshot['pools'] if pool['pool_id'] == CASE.new_pool]
    state = pool['slipstream_context']
    core, block = state['core'], snapshot['reference']['block']
    require(pool['protocol'] == SLIPSTREAM_PROTOCOL and pool['token0'] == CASE.new_token and pool['token1'] == CASE.base_token
            and core['factory'] == CASE.factory['address'] and core['factory_code_sha256'] == CASE.factory['factory_code_sha256']
            and core['implementation'] == CASE.factory['pool_implementation']
            and core['implementation_code_sha256'] == CASE.factory['pool_implementation_code_sha256']
            and core['code_sha256'] == CASE.factory['pool_code_sha256'] and core['tick_spacing'] == SLIPSTREAM_DISCOVERY_TICK_SPACING
            and state['factory_registered'] is True and state['unlocked'] is True and state['observation_cardinality'] > 0
            and state['block_number'] == block['number_or_slot'] and state['block_hash'] == block['hash']
            and state['timestamp'] * 1000 == block['timestamp_ms'], 'SLIPSTREAM_HISTORY_CURRENT_STATE')
    return state


def history_job(status, old, initial):
    queue = status.get('history', {}).get('Queue', {})
    fixed = [job for job in queue.get('Jobs') or [] if job['Reason'] == 'ACCEPTANCE_FIXED_HISTORY_GAP']
    if len(fixed) != 1 or not fixed[0].get('Done'):
        return None
    job = fixed[0]
    require(queue.get('AcceptanceFixedHeight') == old['number_or_slot']
            and job['From'] == job['To'] == old['number_or_slot'] and job['Next'] == old['number_or_slot'] + 1
            and job['LastHash'] == old['hash'] and job['Baseline'] == initial['block']
            and job['CanonicalEpoch'] == initial['canonical_epoch'] and queue['Complete'] is False,
            'SLIPSTREAM_HISTORY_FIXED_JOB')
    return job


def verify_follow(previous, snapshot, journal, recorded):
    reference = snapshot['reference']
    block = reference['block']
    require(reference == dict(previous, block=block, journal_seq=previous['journal_seq'] + 1),
            'SLIPSTREAM_HISTORY_SUCCESSOR_FENCE')
    require(journal['status'] == 200 and len(journal['body']) == 1, 'SLIPSTREAM_HISTORY_SUCCESSOR_JOURNAL')
    record, = journal['body']
    facts = record['normalized_facts']
    require(record['reference'] == reference and record['pools'] == snapshot['pools'] and record['kind'] == 'BLOCK_COMMIT'
            and not facts['reverted_blocks'] and len(facts['blocks']) == 1 and facts['blocks'][0]['block'] == block,
            'SLIPSTREAM_HISTORY_SUCCESSOR_FACTS')
    swaps = [swap for swap in facts['blocks'][0]['swaps'] if swap['pool_id'] == CASE.new_pool]
    for source in recorded:
        logs = factory_receipt_logs(source, block, {CASE.new_pool: (SLIPSTREAM_SWAP,)})
        require(slipstream_receipt_swaps(logs, CASE, block) == swaps, 'SLIPSTREAM_HISTORY_SUCCESSOR_RECEIPTS')
    slipstream_pool(snapshot)
    return record, len(swaps)


def audit_state(endpoints, snapshot, out, witness_path, expected):
    reference = snapshot['reference']
    if witness_path is not None:
        raw, digest = read_object(witness_path, MAX_WITNESS_BUNDLE_BYTES)
        require((expected is None or digest == expected) and len(raw['sources']) == 2 and raw['block'] == reference['block'],
                'SLIPSTREAM_HISTORY_STATE_ARCHIVE')
        entries = raw['sources']
        require(all(isinstance(item, dict) and set(item) == {'source_id', 'records'}
                    and isinstance(item['records'], list) and item['records'] for item in entries),
                'SLIPSTREAM_HISTORY_RETAINED_WITNESSES')
    else:
        entries = [dict(source_id=provider_id(endpoint), records=None) for endpoint in endpoints]
    slipstream_pool(snapshot)
    pools = [pool for pool in snapshot['pools'] if pool['pool_id'] == CASE.new_pool]
    state = []
    for endpoint, item in zip(endpoints, entries, strict=True):
        require(item['source_id'] == provider_id(endpoint), 'SLIPSTREAM_HISTORY_STATE_ARCHIVE_SOURCE')
        witness = WitnessRPC(endpoint, witness_call_limit(CASE), item['records'])
        state.append(read_endpoint(CASE, reference, pools, witness))
        if witness_path is None:
            item['records'] = witness.records
    require(state[0] == state[1], 'SLIPSTREAM_HISTORY_INDEPENDENT_POOL_STATES')
    data = json.dumps(dict(block=reference['block'], sources=entries), separators=(',', ':')).encode() + b'\n'
    require(len(data) <= MAX_WITNESS_BUNDLE_BYTES, 'SLIPSTREAM_HISTORY_STATE_ARCHIVE_SIZE')
    (out / 'pool-state.json').write_bytes(data)
    return hashlib.sha256(data).hexdigest(), [dict(pool_id=pool['pool_id'], fields=sorted(fields))
                                            for pool, fields in zip(pools, state[0], strict=True)]


def parser_config(out, token, port, live_urls, history_urls, proof_url, probe):
    cfg = config_for('chain-parser-go', out / 'parser', token, port)
    cfg['history'].update(enabled=True, max_worker_share=.15, evm_rpc_urls={CASE.chain: history_urls})
    cfg['startup']['max_tail_blocks'] = 8
    cfg['journal'].update(poll_interval_ms=4000, request_timeout_ms=60000,
                          raw_evidence=dict(max_bytes=256 << 20, max_records=10000, max_record_bytes=64 << 20))
    cfg['chains'] = [dict(
        key=CASE.chain, owner_service='chain-parser-go', assignment_version=1, genesis_hash=CASE.genesis,
        confirmation_tag='finalized', auto_reorg_window=8, rpc_urls=live_urls, proof_rpc_url=proof_url,
        block_integrity='known-evm-native-commitments-v2', receipts_mode='bulk-auto',
        native_proof=dict(max_bytes=64 << 20, max_headers=64, max_window_blocks=16, max_transactions=4096, max_lookahead=32),
        provider_probe=dict(historical_height=probe['number_or_slot'], historical_hash=probe['hash'],
                            account='0x1111111111111111111111111111111111111111', timeout_ms=30000, interval_ms=250,
                            max_backoff_ms=30000, max_age_ms=120000, max_providers=2),
        dynamic_catalog=dict(timeout_ms=120000, max_candidates=16, max_pools=16, max_bytes=16 << 20,
                             max_receipts=4096, max_logs=10000, sources=[CASE.factory]),
        pools=[CASE.static_pool], slipstream_journal=True, slipstream_state_proof=True,
        rpc_retry=dict(max_attempts=4, base_backoff_ms=300, max_backoff_ms=2000, attempt_timeout_ms=5000),
    )]
    return cfg


def run_owner(out, binary, endpoints, recorded, probe, blocks, retained, probe_digests):
    height = blocks[0]['number_or_slot']
    miss, release_history = threading.Event(), threading.Event()
    token, port = secrets.token_hex(32), free_port()
    prefix = f'http://127.0.0.1:{port}/internal/chains/{CASE.chain}'
    scope_url, status_url = prefix + '/ensure-pool-scope', prefix + '/source-status'
    initial_ids = {CASE.static_pool['id']}
    pool_ids = initial_ids | {CASE.new_pool}
    processes = {}
    with ExitStack() as stack:
        urls = [proxy(stack, endpoint, lambda: height, rows, retain_all=retained is None,
                      offline=retained is not None, offline_miss=miss, allowed_methods=READ_ONLY_METHODS,
                      available=release_history if 2 <= index < 4 else None)
                for index, (endpoint, rows) in enumerate(zip(endpoints, recorded, strict=True))]
        cfg = parser_config(out, token, port, urls[:2], urls[2:4], urls[4], probe)

        def start_phase(phase):
            sources = out / f'probe-sources-{phase}.json'
            sources.write_text(json.dumps(dict(version=1, phase=phase, endpoints=[
                dict(url=urls[i], source_id=provider_id(endpoints[i])) for i in (0, 1, 4)])))
            controls, audit = probe_control_path(out, phase), out / f'probe-audit-{phase}.json'
            mode = 'record'
            if retained is not None:
                controls.write_bytes(verify_probe_archive(probe_control_path(retained, phase), phase, probe_digests[phase])[0])
                mode = 'replay'
            child = start(stack, 'chain-parser-go', cfg, out / f'process-{phase}', binary, arguments=(
                '--history-fixed-height', str(CASE.creation_height), f'--probe-controls-{mode}', str(controls),
                '--probe-controls-audit', str(audit), '--probe-controls-sources', str(sources),
                '--probe-controls-refresh-schedule', PROBE_HEAD_STEP_SCHEDULE,
            ))
            processes[phase] = (child, controls, audit)
            return child

        owner = start_phase('startup')
        try:
            first = wait_for_snapshot(owner, prefix, token, blocks[0], initial_ids)['reference']
            absent = read_http(scope_url, token, dict(pool_ids=[CASE.new_pool], expected_online_generation=first['online_generation']))
            require(absent['status'] == 404 and absent['body']['error'] == 'POOL_NOT_IN_ADMITTED_CATALOG',
                    'SLIPSTREAM_HISTORY_PRE_ADMISSION')
        finally:
            release_history.set()
        old, _ = check_old_anchor(recorded[2:4])
        admission = wait(owner, status_url, token, lambda status:
                         history_job(status, old, first) is not None and status.get('catalog', {}).get('ready') is True
                         and status['catalog']['pool_count'] == 1 and status['catalog']['anchor']['Hash'] == blocks[0]['hash'],
                         timeout=210)
        scope = ensure_scope(scope_url, token, admission['catalog']['fence']['Generation'], pool_ids)
        created = wait_for_snapshot(owner, prefix, token, blocks[0], pool_ids)
        require(created['reference'] == scope['snapshot_ref'] and created['reference']['online_generation'] > first['online_generation'],
                'SLIPSTREAM_HISTORY_CURRENT_ADMISSION')
        slipstream_pool(created)
        stop(owner)
        owner = start_phase('restart')
        restart_catalog = wait(owner, status_url, token, lambda status:
                               status.get('catalog', {}).get('ready') is True and status['catalog']['pool_count'] == 1
                               and status['catalog']['anchor']['Hash'] == blocks[0]['hash'])
        restored_scope = ensure_scope(scope_url, token, restart_catalog['catalog']['fence']['Generation'], pool_ids)
        restored = wait_for_snapshot(owner, prefix, token, blocks[0], pool_ids)
        previous = restored['reference']
        require(previous == restored_scope['snapshot_ref'] and restored['pools'] == created['pools']
                and previous['online_generation'] > created['reference']['online_generation']
                and previous['journal_seq'] > created['reference']['journal_seq']
                and previous['canonical_epoch'] == created['reference']['canonical_epoch'], 'SLIPSTREAM_HISTORY_RESTART')
        successors = []
        swaps = 0
        for block in blocks[1:]:
            height = block['number_or_slot']
            refresh_provider_at_head(owner, prefix, token, CASE.chain, height, dict(zip(endpoints[:2], recorded[:2])))
            snapshot = wait_for_snapshot(owner, prefix, token, block, pool_ids)
            journal = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
            record, count = verify_follow(previous, snapshot, journal, recorded[:2])
            successors.append(record)
            swaps += count
            previous = record['reference']
    require(not miss.is_set(), 'SLIPSTREAM_HISTORY_UNRECORDED_RPC')
    audits = {}
    for phase, (child, controls, audit) in processes.items():
        _, digest, count = verify_probe_archive(controls, phase, probe_digests.get(phase))
        audits[phase] = check_probe_audit(audit, phase, child, count, retained is not None)
        probe_digests[phase] = digest
    return dict(initial=first, absent=absent, history_job=history_job(admission, old, first), admission=admission['catalog'],
                scope=scope, created=created, restart=restored, successors=successors, discovered_pool_swap_facts=swaps,
                probe_controls_sha256=probe_digests, probe_control_audits=audits)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--parser-acceptance-bin', required=True, type=Path)
    parser.add_argument('--current-height', required=True, type=int)
    parser.add_argument('--current-hash', required=True)
    parser.add_argument('--rpc', action='append', required=True)
    parser.add_argument('--history-rpc', action='append', required=True)
    parser.add_argument('--proof-rpc', required=True)
    parser.add_argument('--witness-rpc', action='append', required=True)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--replay-directory', type=Path)
    parser.add_argument('--current-rpc-cache', type=Path, help='reuse captured recent RPC responses during live collection')
    parser.add_argument('--state-witness', type=Path, help='independent target-pool RPC records to verify with an owner-only replay')
    args = parser.parse_args()
    ensure_manifest = dict(scope=SCOPE, case=NAME, current_height=args.current_height, current_hash=args.current_hash,
                           restart_owner=True, probe_refresh_schedule=PROBE_HEAD_STEP_SCHEDULE)
    require(args.current_height > CASE.creation_height + 8 and re.fullmatch(r'0x[0-9a-f]{64}', args.current_hash),
            'SLIPSTREAM_HISTORY_CURRENT_PIN')
    validate_sources(args.rpc, args.history_rpc, args.proof_rpc, args.witness_rpc)
    endpoints = (*args.rpc, *args.history_rpc, args.proof_rpc)
    ensure_manifest['source_ids'] = [provider_id(value) for value in endpoints]
    out = args.output.resolve()
    out.mkdir(mode=0o700, parents=False)
    retained = args.replay_directory
    require(not retained or not args.current_rpc_cache, 'SLIPSTREAM_HISTORY_REPLAY_CACHE')
    require(not args.state_witness or retained, 'SLIPSTREAM_HISTORY_WITNESS_REQUIRES_OWNER_REPLAY')
    probes = {}
    witness_path = None
    witness_digest = None
    if retained:
        manifest, _ = read_object(retained / ('owner-capture.json' if args.state_witness else 'capture.json'), 64 << 10)
        require(all(manifest.get(key) == value for key, value in ensure_manifest.items() if key != 'source_ids')
                and manifest['source_ids'][:len(endpoints)] == ensure_manifest['source_ids']
                and len(manifest['rpc_sha256']) == len(endpoints), 'SLIPSTREAM_HISTORY_CAPTURE_BINDING')
        if args.state_witness:
            witness_path = args.state_witness
        else:
            require(manifest['witness_source_ids'] == [provider_id(value) for value in args.witness_rpc],
                    'SLIPSTREAM_HISTORY_WITNESS_ARCHIVE_SOURCE')
            witness_path = retained / 'pool-state.json'
            witness_digest = manifest['witness_sha256']
        probes = probe_archive_digests(manifest)
        recorded = [factory_rpc_archive(retained, NAME, i, expected=digest) for i, digest in enumerate(manifest['rpc_sha256'])]
    else:
        height = args.current_height
        with ThreadPoolExecutor(max_workers=4) as workers:
            submitted = [workers.submit(capture_source, endpoint, range(height - 1, height + 3), height + 2)
                         for endpoint in args.rpc]
            submitted += [workers.submit(capture_source, endpoint, (CASE.creation_height,), CASE.creation_height)
                          for endpoint in args.history_rpc]
            recorded = [item.result() for item in submitted] + [{}]
        if args.current_rpc_cache:
            with gzip.open(args.current_rpc_cache, 'rb') as stream:
                payload = stream.read(MAX_WITNESS_BUNDLE_BYTES + 1)
            require(len(payload) <= MAX_WITNESS_BUNDLE_BYTES, 'SLIPSTREAM_HISTORY_RPC_CACHE_SIZE')
            cached = json.loads(payload)
            for index in (0, 1, 4):
                # Fixed-height block and receipt captures take precedence over
                # cached reads gathered while the separate owner was running.
                recorded[index] = cached.get(endpoints[index], {}) | recorded[index]
    probe, blocks = check_current_anchors(recorded[:2], args.current_height, args.current_hash)
    old, creation = check_old_anchor(recorded[2:4])
    report = run_owner(out, args.parser_acceptance_bin.resolve(), endpoints, recorded, probe, blocks, retained, probes)
    check_old_factory_code(recorded[2:4], old)
    report.update(scope_type=SCOPE, case=NAME, old_creation_block=old, old_creation=creation,
                  replayed_rpc_evidence=bool(retained))
    (out / 'owner-report.json').write_text(json.dumps(report, indent=2) + '\n')
    if not retained or args.state_witness:
        ensure_manifest.update(probe_controls_sha256=probes,
                               rpc_sha256=[factory_rpc_archive(out, NAME, i, responses=rows) for i, rows in enumerate(recorded)])
        (out / 'owner-capture.json').write_text(json.dumps(ensure_manifest, indent=2) + '\n')
    last = report['successors'][-1]
    digest, fields = audit_state(args.witness_rpc, last, out, witness_path, witness_digest)
    report.update(witness_sha256=digest, independent_pool_state=fields,
                  protocol_activity_verified=report['discovered_pool_swap_facts'] > 0)
    if not retained or args.state_witness:
        ensure_manifest['witness_source_ids'] = [provider_id(value) for value in args.witness_rpc]
        ensure_manifest['witness_sha256'] = digest
        (out / 'capture.json').write_text(json.dumps(ensure_manifest, indent=2) + '\n')
    (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')
    print(f"Base Slipstream handoff and state verified ({report['discovered_pool_swap_facts']} target pool swaps)")


if __name__ == '__main__':
    main()
