#!/usr/bin/env python3
"""Capture or replay historical Slipstream admission against a recent Base window."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from dataclasses import dataclass, replace
import gzip
import hashlib
import json
from pathlib import Path
import re
import secrets
import threading
import time
from urllib.parse import urlsplit

from configuration import config_for
from current_v2_evidence import pairs, provider_id, require
from launch_parser_windows import read_object
from parser_pool_witness import MAX_WITNESS_BUNDLE_BYTES, WitnessRPC, known_rpc_operator, read_endpoint, witness_call_limit
from public_rpc_smoke import rpc
from slipstream_history_witness import load_active_witness_sources, verify_active_witness_source
from r02_public_factory_process import (
    CASES, FACTORY_RPC_ARCHIVE_MAX, FactoryCase, PROBE_HEAD_STEP_SCHEDULE, SLIPSTREAM_DISCOVERY_TICK_SPACING,
    SLIPSTREAM_SWAP, check_probe_audit, ensure_scope, fact_decoder_base, factory_receipt_logs, factory_rpc_archive,
    free_port, prefetch_evm_block, probe_archive_digests,
    probe_control_path, proxy, read_http, refresh_provider_at_head, rpc_request_key, slipstream_creation_facts,
    slipstream_event_identity, slipstream_receipt_swaps, start, stop, verify_probe_archive, wait,
)


NAME = 'slipstream-history-follow'
SCOPE = 'BASE_SLIPSTREAM_HISTORICAL_ADMISSION_WINDOW'
CASE = CASES['slipstream-swaps-follow']
SLIPSTREAM_PROTOCOL = 'aerodrome-slipstream-context'
READ_ONLY_METHODS = {
    'eth_blockNumber', 'eth_call', 'eth_chainId', 'eth_getBalance', 'eth_getBlockByHash', 'eth_getBlockByNumber',
    'eth_getBlockReceipts', 'eth_getCode', 'eth_getProof', 'eth_getStorageAt', 'eth_getTransactionReceipt',
}


@dataclass(frozen=True)
class HistoryWindow:
    name: str
    case: FactoryCase
    spacing: int
    current_hashes: tuple[str, ...] = ()


LEGACY = HistoryWindow(NAME, CASE, SLIPSTREAM_DISCOVERY_TICK_SPACING)
ACTIVE_HEIGHT = 67579267
ACTIVE_USDC = '0x833589fcd6edb6e08f4c7c32d4f71b54bda02913'
ACTIVE_WETH = '0x4200000000000000000000000000000000000006'
ACTIVE_OLD_HEIGHT = 13899892
ACTIVE_HISTORY_SOURCES = {
    'Base': 'https://mainnet.base.org',
    'Tenderly': 'https://base.gateway.tenderly.co',
}
ACTIVE_NEW_POOL = '0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59'
ACTIVE_SWAP_BLOCK = ACTIVE_HEIGHT + 1
ACTIVE = HistoryWindow('slipstream-active-history-follow', replace(
    CASE, creation_height=ACTIVE_OLD_HEIGHT, probe_height=ACTIVE_OLD_HEIGHT - 1,
    creation_hash='0x47f53e751d6d51aad7d0f9ec517af4daf7114a33046a7954b998bae40638a833',
    probe_hash='0x9d731dca01f3ade78c87dded84a5bcbb91ff800f9b0dc50f72abd1e57d257033',
    new_pool=ACTIVE_NEW_POOL, new_token=ACTIVE_WETH, base_token=ACTIVE_USDC,
    factory=dict(CASE.factory, since=ACTIVE_OLD_HEIGHT, max_initialized_ticks=256, max_steps=8192,
                 slipstream=dict(CASE.factory['slipstream'], max_observations=4096, token_code_sha256={
                     ACTIVE_WETH: CASE.factory['slipstream']['token_code_sha256'][ACTIVE_WETH],
                     ACTIVE_USDC: '98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607',
                 })),
    expected_slipstream_swaps=(
        (ACTIVE_SWAP_BLOCK, dict(tx_hash='0x2c52fe8e05149cb7d8998b13e0ba359c2fdcb46b50b4b49750e45a0ccef08a4a',
                                 tx_index=13, log_index=29, amount0_in='6613773934524880', amount1_in='0',
                                 amount0_out='0', amount1_out='9578593',
                                 concentrated=dict(sqrt_price_x96='3015508109219513268006768', tick=-203537,
                                                   liquidity='82521712175360379'))),
        (ACTIVE_SWAP_BLOCK, dict(tx_hash='0xae90607d6638f00ff773aa76a9cea7b3aa074cbf63a0d0e42d7d12fd1f795931',
                                 tx_index=14, log_index=51, amount0_in='6182147858306094', amount1_in='0',
                                 amount0_out='0', amount1_out='8953425',
                                 concentrated=dict(sqrt_price_x96='3015499513136950996173991', tick=-203537,
                                                   liquidity='82521712175360379'))),
        (ACTIVE_SWAP_BLOCK, dict(tx_hash='0x9deebe60a6f9767ea5e4e2e6a7af6e7e8b88b40cb87b03689ae87fb08b062106',
                                 tx_index=16, log_index=95, amount0_in='4989439933296777', amount1_in='0',
                                 amount0_out='0', amount1_out='7226023',
                                 concentrated=dict(sqrt_price_x96='3015492575513061550541656', tick=-203537,
                                                   liquidity='82521712175360379'))),
    )), 100, (
    '0xde936557169d477eca98096628b0d4a90d520d7c9dfc20784a8238f6135cc19a',
    '0xc5eb37143600ffcd69a9266b6c9175f32ee2b9dacf2180064baff0014902327c',
    '0x179325d865b1027c9a0a639bd8d91f61bfe47832f93d0832501c53f7e1fc3ef0',
))
WINDOWS = {window.name: window for window in (LEGACY, ACTIVE)}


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


def read_sources_file(path):
    sources, _ = read_object(path, 32 << 10)
    require(sources.keys() == {'rpc', 'history_rpc', 'proof_rpc', 'witness_rpc'}
            and all(isinstance(sources[key], list) and all(isinstance(url, str) for url in sources[key])
                    for key in ('rpc', 'history_rpc', 'witness_rpc')) and isinstance(sources['proof_rpc'], str),
            'SLIPSTREAM_HISTORY_SOURCE_FILE')
    return sources


def block_ref(header):
    return dict(chain_key=CASE.chain, number_or_slot=int(header['number'], 16), hash=header['hash'],
                parent_hash=header['parentHash'], timestamp_ms=int(header['timestamp'], 16) * 1000)


def header_at(source, height):
    return source[rpc_request_key('eth_getBlockByNumber', [hex(height), False])]


def capture_source(endpoint, heights, minimum_finalized, cached=None):
    require(int(rpc(endpoint, 'eth_getBlockByNumber', ['finalized', False])['number'], 16) >= minimum_finalized,
            'SLIPSTREAM_HISTORY_UNFINALIZED_WINDOW')
    if cached is not None:
        return capture_cached_blocks(endpoint, heights, cached)
    rows = {}
    for height in heights:
        rows.update(prefetch_evm_block(endpoint, height, True))
    return rows


def capture_cached_blocks(endpoint, heights, cached):
    rows = dict(cached)

    def read(method, params):
        key = rpc_request_key(method, params)
        if key not in rows:
            rows[key] = rpc(endpoint, method, params)
        return rows[key]

    for height in heights:
        header = read('eth_getBlockByNumber', [hex(height), False])
        body = read('eth_getBlockByNumber', [hex(height), True])
        require(header['number'] == body['number'] == hex(height) and header['hash'] == body['hash']
                and header['transactions'] == [tx['hash'] for tx in body['transactions']],
                'SLIPSTREAM_HISTORY_CACHED_BLOCK_IDENTITY')
        hash_header = rows.get(rpc_request_key('eth_getBlockByHash', [header['hash'], False]))
        if hash_header is not None:
            require(all(hash_header[field] == header[field] for field in
                        ('hash', 'number', 'parentHash', 'receiptsRoot', 'transactionsRoot', 'stateRoot', 'transactions')),
                    'SLIPSTREAM_HISTORY_CACHED_HEADER_ALIAS')
        receipts = read('eth_getBlockReceipts', [header['hash']])
        require(isinstance(receipts, list) and len(receipts) == len(header['transactions']),
                'SLIPSTREAM_HISTORY_CACHED_RECEIPT_COUNT')
        for index, (tx, receipt) in enumerate(zip(header['transactions'], receipts, strict=True)):
            require(receipt['blockHash'] == header['hash'] and receipt['transactionHash'] == tx
                    and int(receipt['transactionIndex'], 16) == index,
                    'SLIPSTREAM_HISTORY_CACHED_RECEIPT_IDENTITY')
            key = rpc_request_key('eth_getTransactionReceipt', [tx])
            require(rows.setdefault(key, receipt) == receipt, 'SLIPSTREAM_HISTORY_CACHED_RECEIPT_CONFLICT')
    return rows


def read_rpc_cache(path, max_bytes):
    require(path.is_file() and not path.is_symlink() and path.stat().st_size <= max_bytes,
            'SLIPSTREAM_HISTORY_RPC_CACHE_SIZE')
    with gzip.open(path, 'rb') as stream:
        payload = stream.read(max_bytes + 1)
    require(len(payload) <= max_bytes, 'SLIPSTREAM_HISTORY_RPC_CACHE_SIZE')
    cached = json.loads(payload, object_pairs_hook=pairs)
    require(isinstance(cached, dict) and all(isinstance(rows, dict) for rows in cached.values()),
            'SLIPSTREAM_HISTORY_RPC_CACHE_SHAPE')
    return cached


def active_history_cache(directory):
    cache = {}
    old = ACTIVE.case
    hash_ref = dict(blockHash=old.creation_hash, requireCanonical=True)
    expected = [rpc_request_key('eth_getBlockByHash', [old.creation_hash, False]),
                rpc_request_key('eth_getBlockReceipts', [old.creation_hash]),
                rpc_request_key('eth_getCode', [old.factory['address'], hash_ref])]
    for provider, endpoint in ACTIVE_HISTORY_SOURCES.items():
        raw, _ = read_object(directory / f'creation-{provider}.json', MAX_WITNESS_BUNDLE_BYTES)
        require(raw.get('endpoint') == endpoint and isinstance(raw.get('responses'), list)
                and len(raw['responses']) == len(expected), 'SLIPSTREAM_HISTORY_OLD_CACHE_SOURCE')
        evidence = {}
        for entry, key in zip(raw['responses'], expected, strict=True):
            request, response = entry['request'], entry['response']
            require(rpc_request_key(request['method'], request['params']) == key
                    and response.get('jsonrpc') == '2.0' and request.get('id') == response.get('id')
                    and 'error' not in response and response.get('result') is not None,
                    'SLIPSTREAM_HISTORY_OLD_CACHE_RESPONSE')
            evidence[key] = response['result']
        cache[endpoint] = evidence
    return cache


def check_old_anchor(history, window=LEGACY):
    case = window.case
    headers = [header_at(rows, case.creation_height) for rows in history]
    old = [block_ref(header) for header in headers]
    require(old[0] == old[1] and old[0]['hash'] == case.creation_hash and old[0]['parent_hash'] == case.probe_hash,
            'SLIPSTREAM_HISTORY_CREATION_ANCHOR')
    require(all(headers[0][key] == headers[1][key] for key in ('receiptsRoot', 'transactionsRoot', 'transactions')),
            'SLIPSTREAM_HISTORY_CREATION_COMMITMENTS')
    facts = [slipstream_creation_facts(case, old[0], rows, tick_spacing=window.spacing) for rows in history]
    require(facts[0] == facts[1], 'SLIPSTREAM_HISTORY_CREATION_FACTS')
    if window is ACTIVE:
        created, initialized = facts[0]['creation'], facts[0]['initialization']
        require(created == dict(tx_hash='0xe2f4a26047a1cb5e730c90d26ebdb3a2a84e7648abea500d025b3efcece5c141',
                                tx_index=45, log_index=197)
                and initialized['log_index'] == 196, 'SLIPSTREAM_HISTORY_ACTIVE_CREATION_FACTS')
    return old[0], facts[0]


def check_old_factory_code(history, old, window=LEGACY):
    factory = window.case.factory
    key = rpc_request_key('eth_getCode', [factory['address'], dict(blockHash=old['hash'], requireCanonical=True)])
    for source in history:
        code = source[key]
        require(isinstance(code, str) and re.fullmatch(r'0x(?:[0-9a-fA-F]{2})+', code)
                and hashlib.sha256(bytes.fromhex(code[2:])).hexdigest() == factory['factory_code_sha256'],
                'SLIPSTREAM_HISTORY_CREATION_FACTORY_CODE')


def check_current_anchors(online, height, anchored_hash, window=LEGACY):
    blocks = [block_ref(header_at(online[0], number)) for number in range(height, height + 3)]
    require(blocks[0]['hash'] == anchored_hash and blocks[0]['number_or_slot'] == height
            and all(block_ref(header_at(online[1], block['number_or_slot'])) == block for block in blocks)
            and all(current['parent_hash'] == previous['hash'] and current['number_or_slot'] == previous['number_or_slot'] + 1
                    for previous, current in zip(blocks, blocks[1:])), 'SLIPSTREAM_HISTORY_CURRENT_ANCESTRY')
    if window.current_hashes:
        require([block['hash'] for block in blocks] == list(window.current_hashes),
                'SLIPSTREAM_HISTORY_ACTIVE_CURRENT_PINS')
    probe = block_ref(header_at(online[0], height - 1))
    require(probe == block_ref(header_at(online[1], height - 1)) and probe['hash'] == blocks[0]['parent_hash'],
            'SLIPSTREAM_HISTORY_PROBE_PARENT')
    return probe, blocks


def wait_for_snapshot(child, prefix, token, block, pool_ids):
    snapshot = wait(child, prefix + '/baseline', token, lambda row:
                    row['reference']['block'] == block and {pool['pool_id'] for pool in row['pools']} == pool_ids)
    require(snapshot['reference']['owner_service'] == 'chain-parser-go', 'SLIPSTREAM_HISTORY_OWNER')
    return snapshot


def slipstream_pool(snapshot, window=LEGACY):
    case = window.case
    pool, = [pool for pool in snapshot['pools'] if pool['pool_id'] == case.new_pool]
    state = pool['slipstream_context']
    core, block = state['core'], snapshot['reference']['block']
    require(pool['protocol'] == SLIPSTREAM_PROTOCOL and pool['token0'] == case.new_token and pool['token1'] == case.base_token
            and core['factory'] == case.factory['address'] and core['factory_code_sha256'] == case.factory['factory_code_sha256']
            and core['implementation'] == case.factory['pool_implementation']
            and core['implementation_code_sha256'] == case.factory['pool_implementation_code_sha256']
            and core['code_sha256'] == case.factory['pool_code_sha256'] and core['tick_spacing'] == window.spacing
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


def verify_follow(previous, snapshot, journal, recorded, window=LEGACY):
    case = window.case
    reference = snapshot['reference']
    block = reference['block']
    require(reference == dict(previous, block=block, journal_seq=previous['journal_seq'] + 1)
            and block['parent_hash'] == previous['block']['hash']
            and block['number_or_slot'] == previous['block']['number_or_slot'] + 1,
            'SLIPSTREAM_HISTORY_SUCCESSOR_FENCE')
    require(journal['status'] == 200 and len(journal['body']) == 1, 'SLIPSTREAM_HISTORY_SUCCESSOR_JOURNAL')
    record, = journal['body']
    facts = record['normalized_facts']
    require(record['reference'] == reference and record['pools'] == snapshot['pools'] and record['kind'] == 'BLOCK_COMMIT'
            and fact_decoder_base(facts['decoder_version']) == 'base-slipstream-swaps/1'
            and not facts['reverted_blocks'] and len(facts['blocks']) == 1 and facts['blocks'][0]['block'] == block,
            'SLIPSTREAM_HISTORY_SUCCESSOR_FACTS')
    swaps = [swap for swap in facts['blocks'][0]['swaps'] if swap['pool_id'] == case.new_pool]
    for source in recorded:
        logs = factory_receipt_logs(source, block, {case.new_pool: (SLIPSTREAM_SWAP,)})
        require(slipstream_receipt_swaps(logs, case, block) == swaps, 'SLIPSTREAM_HISTORY_SUCCESSOR_RECEIPTS')
    if window is ACTIVE:
        expected = [slipstream_event_identity(case, block, swap) for number, swap in case.expected_slipstream_swaps
                    if number == block['number_or_slot']]
        require(swaps == expected, 'SLIPSTREAM_HISTORY_ACTIVE_EXPECTED_SWAPS')
    state = slipstream_pool(snapshot, window)
    if swaps:
        last = swaps[-1]['concentrated']
        require(all(last[field] == state['core'][field] for field in ('sqrt_price_x96', 'tick')),
                'SLIPSTREAM_HISTORY_SUCCESSOR_SWAP_STATE')
    return record, len(swaps)


def audit_state(endpoints, snapshot, out, witness_path, expected, *, window=LEGACY, active_evidence=None):
    reference = snapshot['reference']
    case = window.case
    data = None
    if witness_path is not None:
        # Verify and copy the exact retained witness bytes, including its JSON
        # encoding. The replay report carries the digest of what it consumed.
        require(not witness_path.is_symlink() and witness_path.is_file()
                and witness_path.stat().st_size <= MAX_WITNESS_BUNDLE_BYTES, 'SLIPSTREAM_HISTORY_STATE_ARCHIVE')
        with witness_path.open('rb') as stream:
            data = stream.read(MAX_WITNESS_BUNDLE_BYTES + 1)
        require(len(data) <= MAX_WITNESS_BUNDLE_BYTES, 'SLIPSTREAM_HISTORY_STATE_ARCHIVE_SIZE')
        require(expected is None or hashlib.sha256(data).hexdigest() == expected, 'SLIPSTREAM_HISTORY_STATE_ARCHIVE')
        raw = json.loads(data, object_pairs_hook=pairs)
        require(isinstance(raw, dict) and isinstance(raw.get('sources'), list) and len(raw['sources']) == 2
                and raw.get('block') == reference['block'],
                'SLIPSTREAM_HISTORY_STATE_ARCHIVE')
        entries = raw['sources']
        require(all(isinstance(item, dict) and isinstance(item.get('records'), list) and item['records']
                    and (window is ACTIVE or set(item) == {'source_id', 'records'}) for item in entries),
                'SLIPSTREAM_HISTORY_RETAINED_WITNESSES')
    elif active_evidence is not None:
        require(window is ACTIVE, 'SLIPSTREAM_HISTORY_ACTIVE_WITNESS_CASE')
        entries = load_active_witness_sources(active_evidence, endpoints, reference['block'])
    else:
        entries = [dict(source_id=provider_id(endpoint), records=None) for endpoint in endpoints]
    slipstream_pool(snapshot, window)
    pools = [pool for pool in snapshot['pools'] if pool['pool_id'] == case.new_pool]
    state = []
    for endpoint, item in zip(endpoints, entries, strict=True):
        require(item['source_id'] == provider_id(endpoint), 'SLIPSTREAM_HISTORY_STATE_ARCHIVE_SOURCE')
        if 'oracle_multicall' in item:
            require(window is ACTIVE, 'SLIPSTREAM_HISTORY_ACTIVE_WITNESS_CASE')
            witness = verify_active_witness_source(endpoint, item, reference['block'], case)
            state.append(read_endpoint(case, reference, pools, witness))
            witness.require_consumed()
        else:
            require(set(item) == {'source_id', 'records'}, 'SLIPSTREAM_HISTORY_RETAINED_WITNESSES')
            witness = WitnessRPC(endpoint, witness_call_limit(case), item['records'])
            state.append(read_endpoint(case, reference, pools, witness))
        if witness_path is None and active_evidence is None:
            item['records'] = witness.records
    require(state[0] == state[1], 'SLIPSTREAM_HISTORY_INDEPENDENT_POOL_STATES')
    if data is None:
        data = json.dumps(dict(block=reference['block'], sources=entries), separators=(',', ':')).encode() + b'\n'
    require(len(data) <= MAX_WITNESS_BUNDLE_BYTES, 'SLIPSTREAM_HISTORY_STATE_ARCHIVE_SIZE')
    require((out / 'pool-state.json').write_bytes(data) == len(data), 'SLIPSTREAM_HISTORY_STATE_ARCHIVE_WRITE')
    return hashlib.sha256(data).hexdigest(), [dict(pool_id=pool['pool_id'], fields=sorted(fields))
                                            for pool, fields in zip(pools, state[0], strict=True)]


def parser_config(out, token, port, live_urls, history_urls, proof_url, probe, window=LEGACY):
    case = window.case
    cfg = config_for('chain-parser-go', out / 'parser', token, port)
    cfg['history'].update(enabled=True, max_worker_share=.15, evm_rpc_urls={case.chain: history_urls})
    cfg['startup']['max_tail_blocks'] = 8
    cfg['journal'].update(poll_interval_ms=4000, request_timeout_ms=60000,
                          raw_evidence=dict(max_bytes=256 << 20, max_records=10000, max_record_bytes=64 << 20))
    cfg['chains'] = [dict(
        key=case.chain, owner_service='chain-parser-go', assignment_version=1, genesis_hash=case.genesis,
        confirmation_tag='finalized', auto_reorg_window=8, rpc_urls=live_urls, proof_rpc_url=proof_url,
        block_integrity='known-evm-native-commitments-v2', receipts_mode='bulk-auto',
        native_proof=dict(max_bytes=64 << 20, max_headers=64, max_window_blocks=16, max_transactions=4096, max_lookahead=32),
        provider_probe=dict(historical_height=probe['number_or_slot'], historical_hash=probe['hash'],
                            account='0x1111111111111111111111111111111111111111', timeout_ms=30000, interval_ms=250,
                            max_backoff_ms=30000, max_age_ms=120000, max_providers=2),
        dynamic_catalog=dict(timeout_ms=120000, max_candidates=16, max_pools=16, max_bytes=16 << 20,
                             max_receipts=4096, max_logs=10000, sources=[case.factory]),
        pools=[case.static_pool], slipstream_journal=True, slipstream_state_proof=True,
        rpc_retry=dict(max_attempts=4, base_backoff_ms=300, max_backoff_ms=2000, attempt_timeout_ms=5000),
    )]
    if window is ACTIVE:
        cfg['chains'][0]['proof_rpc_storage_batch_size'] = 256
    return cfg


def audit_outage_startup(directory, expected=None, *, recording=True):
    # Expansion can publish its snapshot before the last admission check.
    # Inspect the entire closed startup log, not just the first rejection.
    path = directory / 'process-startup/service.log'
    require(path.is_file() and not path.is_symlink() and 0 < path.stat().st_size <= 4 << 20,
            'SLIPSTREAM_OUTAGE_LOG')
    raw = path.read_bytes()
    events, scopes = [], []
    for line in raw.splitlines():
        row = json.loads(line, object_pairs_hook=pairs)
        if row['event'] != 'historical_factory_admission_pending':
            require(row.get('level') != 'error' and not row['event'].endswith(('_failed', '_pending'))
                    and row['event'] != 'writer_lease_lost' and not row.get('fields', {}).get('error_code'),
                    'SLIPSTREAM_OUTAGE_UNEXPECTED_ERROR')
        if row['event'] not in ('historical_factory_admission_pending', 'scope_owner_committed'):
            continue
        fields = row['fields']
        require(fields['chain_key'] == ACTIVE.case.chain, 'SLIPSTREAM_OUTAGE_CHAIN')
        if row['event'] == 'scope_owner_committed':
            scopes.append(fields['scope_pool_count'])
        else:
            require(fields['error_code'] == 'RPC_PROOF_WINDOW_UNAVAILABLE', 'SLIPSTREAM_OUTAGE_UNEXPECTED_ERROR')
            require(scopes == [1], 'SLIPSTREAM_OUTAGE_EVENT_ORDER')
            events.append(row)
    require(scopes == [1, 2] and len(events) >= (2 if recording else 1)
            and (expected is None or events == expected), 'SLIPSTREAM_OUTAGE_LOG_EVENTS')
    return hashlib.sha256(raw).hexdigest()


def check_outage_capture(directory, manifest):
    digest = audit_outage_startup(directory)
    require(manifest.get('outage_startup_log_sha256') == digest, 'SLIPSTREAM_OUTAGE_LOG_DIGEST')
    return digest


class ProofWindowOutage:
    """Withhold only retained first-head target pool proofs until the owner rejects admission."""

    def __init__(self, code, log):
        require(code in (-32602, -32603), 'SLIPSTREAM_OUTAGE_CODE')
        self.error = dict(code=code, message='distance to target block exceeds maximum proof window')
        self.lock = threading.Lock()
        self.injected = threading.Event()
        self.log = log
        self.offset = None
        self.blocked = set()
        self.restored = set()
        self.released = False

    def __call__(self, params):
        if not (len(params) == 3 and params[0] == ACTIVE_NEW_POOL
                and params[2] == dict(blockHash=ACTIVE.current_hashes[0], requireCanonical=True)):
            return None
        digest = hashlib.sha256(rpc_request_key('eth_getProof', params).encode()).hexdigest()
        with self.lock:
            if self.released:
                self.restored.add(digest)
                return None
            if self.offset is None:
                self.offset = self.log.stat().st_size
            self.blocked.add(digest)
            self.injected.set()
            return self.error

    def pending_events(self):
        with self.lock:
            offset = self.offset
            if offset is None:
                return []
        events = []
        with self.log.open('rb') as stream:
            stream.seek(offset)
            for line in stream:
                if not line.endswith(b'\n'):
                    break
                event = json.loads(line)
                fields = event.get('fields', {})
                if (event.get('event') == 'historical_factory_admission_pending'
                        and fields.get('chain_key') == ACTIVE.case.chain
                        and fields.get('error_code') == 'RPC_PROOF_WINDOW_UNAVAILABLE'):
                    events.append(event)
        return events

    def check_absent(self, owner, prefix, token, first):
        busy = 0
        deadline = time.monotonic() + 30
        while True:
            reply = read_http(prefix + '/ensure-pool-scope', token, dict(
                pool_ids=[ACTIVE_NEW_POOL], expected_online_generation=first['online_generation']))
            status, body = reply['status'], reply.get('body', {})
            if status == 404 and body.get('error') == 'POOL_NOT_IN_ADMITTED_CATALOG' and body.get('ready') is False:
                return reply, busy
            require(status == 429 and body.get('error') == 'CHAIN_ACTOR_BUSY' and body.get('ready') is False
                    and owner.poll() is None and time.monotonic() < deadline, f'SLIPSTREAM_OUTAGE_SCOPE:{status}')
            busy += 1
            time.sleep(.01)

    def release(self, owner, prefix, token, old, initial, *, recording):
        first = initial['reference']
        deadline = time.monotonic() + 150
        # A slow catalog poll can miss the actor's idle interval and force
        # another full admission attempt, consuming extra probe controls.
        # Wake on injection, then require the real owner classification.
        while not self.injected.wait(.6):
            require(owner.poll() is None and time.monotonic() < deadline, 'SLIPSTREAM_OUTAGE_NOT_INJECTED')
            status = read_http(prefix + '/source-status', token)
            if status['status'] == 200:
                require(status['body']['catalog']['pool_count'] == 0, 'SLIPSTREAM_OUTAGE_PREMATURE_ADMISSION')
        # A buffered wake can start a second admission before the actor
        # accepts the scope check. Record real probe draws for both attempts.
        # Replay consumes them in order, including the second if needed.
        minimum = 2 if recording else 1
        while len(self.pending_events()) < minimum:
            require(owner.poll() is None and time.monotonic() < deadline, 'SLIPSTREAM_OUTAGE_NOT_CLASSIFIED')
            time.sleep(.005)
        absent, busy = self.check_absent(owner, prefix, token, first)
        baseline = read_http(prefix + '/baseline', token)
        require(baseline['status'] == 200 and baseline['body'] == initial, 'SLIPSTREAM_OUTAGE_BASELINE')
        while True:
            status = read_http(prefix + '/source-status', token)
            if status['status'] == 200:
                catalog = status['body']['catalog']
                require(catalog['pool_count'] == 0, 'SLIPSTREAM_OUTAGE_PREMATURE_ADMISSION')
                job = history_job(status['body'], old, first)
                if job is not None:
                    break
            require(owner.poll() is None and time.monotonic() < deadline, 'SLIPSTREAM_OUTAGE_HISTORY')
            time.sleep(.05)
        with self.lock:
            self.released = True
        events = self.pending_events()
        require(len(events) >= minimum, 'SLIPSTREAM_OUTAGE_EVENTS')
        return dict(error=self.error, event=events[0], pending_events=events, pending_count=len(events),
                    history_job=job, catalog=catalog, baseline=baseline['body'], absent=absent, actor_busy=busy)

    def recovery(self):
        with self.lock:
            require(self.released and self.blocked and self.blocked <= self.restored, 'SLIPSTREAM_OUTAGE_RETRY')
            return sorted(self.blocked)


def run_owner(out, binary, endpoints, recorded, probe, blocks, retained, probe_digests, window=LEGACY, *,
              proof_window_outage=None):
    case = window.case
    height = blocks[0]['number_or_slot']
    miss, release_history = threading.Event(), threading.Event()
    token, port = secrets.token_hex(32), free_port()
    prefix = f'http://127.0.0.1:{port}/internal/chains/{case.chain}'
    scope_url, status_url = prefix + '/ensure-pool-scope', prefix + '/source-status'
    initial_ids = {case.static_pool['id']}
    pool_ids = initial_ids | {case.new_pool}
    processes = {}
    outage = None
    if proof_window_outage is not None:
        require(window is ACTIVE, 'SLIPSTREAM_OUTAGE_ACTIVE_ONLY')
        outage = ProofWindowOutage(proof_window_outage, out / 'process-startup/service.log')
    with ExitStack() as stack:
        urls = [proxy(stack, endpoint, lambda: height, rows, retain_all=retained is None,
                      offline=retained is not None or (outage is not None and index == 4),
                      offline_miss=miss, allowed_methods=READ_ONLY_METHODS,
                      available=release_history if 2 <= index < 4 else None,
                      replay_proof_error=outage if index == 4 else None)
                for index, (endpoint, rows) in enumerate(zip(endpoints, recorded, strict=True))]
        cfg = parser_config(out, token, port, urls[:2], urls[2:4], urls[4], probe, window)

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
                '--history-fixed-height', str(case.creation_height), f'--probe-controls-{mode}', str(controls),
                '--probe-controls-audit', str(audit), '--probe-controls-sources', str(sources),
                '--probe-controls-refresh-schedule', PROBE_HEAD_STEP_SCHEDULE,
            ))
            processes[phase] = (child, controls, audit)
            return child

        owner = start_phase('startup')
        try:
            initial = wait_for_snapshot(owner, prefix, token, blocks[0], initial_ids)
            first = initial['reference']
            absent = read_http(scope_url, token, dict(pool_ids=[case.new_pool], expected_online_generation=first['online_generation']))
            require(absent['status'] == 404 and absent['body']['error'] == 'POOL_NOT_IN_ADMITTED_CATALOG',
                    'SLIPSTREAM_HISTORY_PRE_ADMISSION')
        finally:
            release_history.set()
        old, _ = check_old_anchor(recorded[2:4], window)
        extra = {}
        if outage:
            extra['proof_window_outage'] = outage.release(owner, prefix, token, old, initial, recording=retained is None)
        admission = wait(owner, status_url, token, lambda status:
                         history_job(status, old, first) is not None and status.get('catalog', {}).get('ready') is True
                         and status['catalog']['pool_count'] == 1 and status['catalog']['anchor']['Hash'] == blocks[0]['hash'],
                         timeout=210)
        if outage:
            extra['proof_window_outage']['retried_request_sha256'] = outage.recovery()
        scope = ensure_scope(scope_url, token, admission['catalog']['fence']['Generation'], pool_ids)
        created = wait_for_snapshot(owner, prefix, token, blocks[0], pool_ids)
        require(created['reference'] == scope['snapshot_ref'] and created['reference']['online_generation'] > first['online_generation'],
                'SLIPSTREAM_HISTORY_CURRENT_ADMISSION')
        slipstream_pool(created, window)
        stop(owner)
        if outage:
            fault = extra['proof_window_outage']
            fault['startup_log_sha256'] = audit_outage_startup(out, fault['pending_events'], recording=retained is None)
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
            refresh_provider_at_head(owner, prefix, token, case.chain, height, dict(zip(endpoints[:2], recorded[:2])))
            snapshot = wait_for_snapshot(owner, prefix, token, block, pool_ids)
            journal = read_http(f"{prefix}/journal?after={previous['journal_seq']}", token)
            record, count = verify_follow(previous, snapshot, journal, recorded[:2], window)
            successors.append(record)
            swaps += count
            previous = record['reference']
        if window is ACTIVE:
            require(swaps == len(case.expected_slipstream_swaps) == 3, 'SLIPSTREAM_HISTORY_ACTIVE_SWAP_COUNT')
    require(not miss.is_set(), 'SLIPSTREAM_HISTORY_UNRECORDED_RPC')
    audits = {}
    for phase, (child, controls, audit) in processes.items():
        _, digest, count = verify_probe_archive(controls, phase, probe_digests.get(phase))
        audits[phase] = check_probe_audit(audit, phase, child, count, retained is not None)
        probe_digests[phase] = digest
    return dict(initial=first, absent=absent, history_job=history_job(admission, old, first), admission=admission['catalog'],
                scope=scope, created=created, restart=restored, successors=successors, discovered_pool_swap_facts=swaps,
                probe_controls_sha256=probe_digests, probe_control_audits=audits, **extra)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--parser-acceptance-bin', required=True, type=Path)
    parser.add_argument('--case', choices=WINDOWS, default=NAME)
    parser.add_argument('--current-height', type=int)
    parser.add_argument('--current-hash')
    parser.add_argument('--rpc', action='append')
    parser.add_argument('--history-rpc', action='append')
    parser.add_argument('--proof-rpc')
    parser.add_argument('--witness-rpc', action='append')
    parser.add_argument('--sources-file', type=Path, help='JSON containing rpc, history_rpc, proof_rpc and witness_rpc')
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--replay-directory', type=Path)
    parser.add_argument('--proof-window-outage', type=int, choices=(-32602, -32603),
                        help='Require a target pool proof outage and recovery on the active window')
    parser.add_argument('--expected-capture-sha256', help='independent SHA-256 of the complete replay capture.json')
    parser.add_argument('--current-rpc-cache', type=Path, help='reuse captured recent RPC responses during live collection')
    parser.add_argument('--active-evidence-directory', type=Path,
                        help='reuse the named active window\'s old and recent raw RPC and state witnesses')
    parser.add_argument('--state-witness', type=Path, help='independent target-pool RPC records to verify with an owner-only replay')
    args = parser.parse_args()
    configured_sources = (args.rpc, args.history_rpc, args.proof_rpc, args.witness_rpc)
    if args.sources_file is not None:
        if any(value is not None for value in configured_sources):
            parser.error('--sources-file replaces --rpc, --history-rpc, --proof-rpc and --witness-rpc')
        for key, value in read_sources_file(args.sources_file).items():
            setattr(args, key, value)
    elif any(value is None for value in configured_sources):
        parser.error('--rpc, --history-rpc, --proof-rpc and --witness-rpc are required without --sources-file')
    if args.expected_capture_sha256 is not None:
        if args.replay_directory is None or args.state_witness is not None:
            parser.error('--expected-capture-sha256 requires a complete --replay-directory without --state-witness')
        if re.fullmatch(r'[0-9a-f]{64}', args.expected_capture_sha256) is None:
            parser.error('--expected-capture-sha256 must be a lowercase SHA-256 digest')
    window = WINDOWS[args.case]
    if args.proof_window_outage is not None and (window is not ACTIVE or not (
            args.expected_capture_sha256 or args.active_evidence_directory)):
        parser.error('--proof-window-outage requires active evidence or a pinned active replay')
    case = window.case
    height, block_hash = args.current_height, args.current_hash
    if window is ACTIVE:
        require(height in (None, ACTIVE_HEIGHT) and block_hash in (None, window.current_hashes[0]),
                'SLIPSTREAM_HISTORY_ACTIVE_CURRENT_PINS')
        height, block_hash = ACTIVE_HEIGHT, window.current_hashes[0]
    ensure_manifest = dict(scope=SCOPE, case=window.name, current_height=height, current_hash=block_hash,
                           restart_owner=True, probe_refresh_schedule=PROBE_HEAD_STEP_SCHEDULE)
    if args.proof_window_outage is not None:
        ensure_manifest['proof_window_outage'] = args.proof_window_outage
    require(height is not None and height > case.creation_height + 8
            and isinstance(block_hash, str) and re.fullmatch(r'0x[0-9a-f]{64}', block_hash),
            'SLIPSTREAM_HISTORY_CURRENT_PIN')
    validate_sources(args.rpc, args.history_rpc, args.proof_rpc, args.witness_rpc)
    endpoints = (*args.rpc, *args.history_rpc, args.proof_rpc)
    ensure_manifest['source_ids'] = [provider_id(value) for value in endpoints]
    retained = args.replay_directory
    require(not retained or not args.current_rpc_cache, 'SLIPSTREAM_HISTORY_REPLAY_CACHE')
    require(not args.state_witness or retained, 'SLIPSTREAM_HISTORY_WITNESS_REQUIRES_OWNER_REPLAY')
    active_evidence = args.active_evidence_directory
    require(active_evidence is None or (window is ACTIVE and retained is None and args.current_rpc_cache is None
                                       and active_evidence.is_dir() and not active_evidence.is_symlink()),
            'SLIPSTREAM_HISTORY_ACTIVE_EVIDENCE_CASE')
    manifest_path = None
    if retained:
        manifest_path = retained / ('owner-capture.json' if args.state_witness else 'capture.json')
        manifest, manifest_digest = read_object(manifest_path, 64 << 10)
        require(args.expected_capture_sha256 is None or manifest_digest == args.expected_capture_sha256,
                'SLIPSTREAM_HISTORY_CAPTURE_SHA256')
    out = args.output.resolve()
    out.mkdir(mode=0o700, parents=False)
    probes = {}
    witness_path = None
    witness_digest = None
    if retained:
        source_ids, archive_digests = manifest.get('source_ids'), manifest.get('rpc_sha256')
        require(manifest.get('proof_window_outage') == args.proof_window_outage, 'SLIPSTREAM_OUTAGE_CAPTURE')
        require(all(manifest.get(key) == value for key, value in ensure_manifest.items() if key != 'source_ids')
                and isinstance(source_ids, list) and source_ids[:len(endpoints)] == ensure_manifest['source_ids']
                and isinstance(archive_digests, list) and len(archive_digests) == len(endpoints)
                and all(isinstance(value, str) and re.fullmatch(r'[0-9a-f]{64}', value) is not None
                        for value in archive_digests), 'SLIPSTREAM_HISTORY_CAPTURE_BINDING')
        if args.state_witness:
            witness_path = args.state_witness
        else:
            require(manifest.get('witness_source_ids') == [provider_id(value) for value in args.witness_rpc],
                    'SLIPSTREAM_HISTORY_WITNESS_ARCHIVE_SOURCE')
            witness_path = retained / 'pool-state.json'
            witness_digest = manifest.get('witness_sha256')
            require(isinstance(witness_digest, str) and re.fullmatch(r'[0-9a-f]{64}', witness_digest) is not None,
                    'SLIPSTREAM_HISTORY_WITNESS_ARCHIVE_SHA256')
        probes = probe_archive_digests(manifest)
        recorded = [factory_rpc_archive(retained, window.name, i, expected=digest)
                    for i, digest in enumerate(archive_digests)]
        if args.proof_window_outage is not None:
            log_digest = check_outage_capture(retained, manifest)
    else:
        recent_cache, history_cache = {}, {}
        if active_evidence is not None:
            recent_cache = read_rpc_cache(active_evidence / 'recorded-rpc.json.gz', FACTORY_RPC_ARCHIVE_MAX)
            history_cache = active_history_cache(active_evidence)
            require(all(endpoint in recent_cache for endpoint in (*args.rpc, args.proof_rpc))
                    and all(endpoint in history_cache for endpoint in args.history_rpc),
                    'SLIPSTREAM_HISTORY_ACTIVE_CACHE_ENDPOINTS')
        elif args.current_rpc_cache:
            limit = FACTORY_RPC_ARCHIVE_MAX if window is ACTIVE else MAX_WITNESS_BUNDLE_BYTES
            recent_cache = read_rpc_cache(args.current_rpc_cache, limit)
        with ThreadPoolExecutor(max_workers=4) as workers:
            submitted = [workers.submit(capture_source, endpoint, range(height - 1, height + 3), height + 2,
                                        recent_cache.get(endpoint, {}) if window is ACTIVE else None)
                         for endpoint in args.rpc]
            submitted += [workers.submit(capture_source, endpoint, (case.creation_height,), case.creation_height,
                                         history_cache.get(endpoint, {}) if window is ACTIVE else None)
                          for endpoint in args.history_rpc]
            recorded = [item.result() for item in submitted] + [recent_cache.get(args.proof_rpc, {})]
        if args.current_rpc_cache and window is LEGACY:
            for index in (0, 1):
                # Fixed-height block and receipt captures take precedence over
                # cached reads gathered while the separate owner was running.
                recorded[index] = recent_cache.get(endpoints[index], {}) | recorded[index]
    probe, blocks = check_current_anchors(recorded[:2], height, block_hash, window)
    old, creation = check_old_anchor(recorded[2:4], window)
    report = run_owner(out, args.parser_acceptance_bin.resolve(), endpoints, recorded, probe, blocks, retained, probes,
                       window, proof_window_outage=args.proof_window_outage)
    check_old_factory_code(recorded[2:4], old, window)
    report.update(scope_type=SCOPE, case=window.name, old_creation_block=old, old_creation=creation,
                  replayed_rpc_evidence=bool(retained))
    if args.proof_window_outage is not None:
        if retained:
            report['proof_window_outage']['capture_log_sha256'] = log_digest
        else:
            ensure_manifest['outage_startup_log_sha256'] = report['proof_window_outage']['startup_log_sha256']
    (out / 'owner-report.json').write_text(json.dumps(report, indent=2) + '\n')
    if not retained or args.state_witness:
        ensure_manifest.update(probe_controls_sha256=probes,
                               rpc_sha256=[factory_rpc_archive(out, window.name, i, responses=rows)
                                           for i, rows in enumerate(recorded)])
        (out / 'owner-capture.json').write_text(json.dumps(ensure_manifest, indent=2) + '\n')
    last = report['successors'][-1]
    digest, fields = audit_state(args.witness_rpc, last, out, witness_path, witness_digest,
                                 window=window, active_evidence=active_evidence)
    if manifest_path is not None:
        require(read_object(manifest_path, 64 << 10)[1] == manifest_digest, 'SLIPSTREAM_HISTORY_CAPTURE_CHANGED')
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
