#!/usr/bin/env python3
"""Capture a public EVM owner's contiguous journal and replay its numbered blocks."""
import argparse
import copy
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, nullcontext
from datetime import datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from ipaddress import ip_address
import json
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
from urllib.parse import urlsplit

from beacon_owner_archive import LIMITS as REPLAY_LIMITS
from configuration import config_for as service_config
from current_v2_evidence import (PARLIA_OWNER_EVIDENCE, canonical, is_parlia_owner_artifact, pairs, provider_id,
                                 require, rpc_observation, sealed_payload, sha)
from public_rpc_smoke import (OP_STACK_V2_PROBE_CHAINS, ROOT, V3_MULTICALL, V3_PROBE_PROTOCOLS, check_public_pool,
                              check_snapshot, op_stack_v2_identity, owner_process, pool_amount_out, probe_owner_chain,
                              rpc, rpc_wire, volatile_minimum_input)
from r01_public_catalog_evm_process import read_http
from replay_beacon_window import ArchiveRPC, FILE_LIMIT, REPLAY_METHODS, STAGED_SETTLEMENT, STAGED_V1, STAGED_V2, read_window

V2_SWAP_TOPIC = '0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822'
OP_STACK_V2_SWAP_TOPIC = '0xb3e2773606abfd36b5bd91394b3a54d1398336c65005baf7bf7a05efeffaf75b'
UNISWAP_V3_SWAP_TOPIC = '0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67'
PANCAKE_V3_SWAP_TOPIC = '0x19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83'
BSC_SWAP_WITNESS = 'https://bsc-rpc.publicnode.com'
ETHEREUM_SWAP_WITNESS = 'https://ethereum-rpc.publicnode.com'
UNISWAP_V3_SWAP_WITNESSES = {
    'evm:1': ETHEREUM_SWAP_WITNESS,
    'evm:10': 'https://optimism-rpc.publicnode.com',
    'evm:137': 'https://polygon.gateway.tenderly.co',
    'evm:8453': 'https://base-rpc.publicnode.com',
    'evm:42161': 'https://arbitrum-one-rpc.publicnode.com',
}
SWAP_WITNESSES = {
    ('evm:1', 'uniswap-v2-complete'): (ETHEREUM_SWAP_WITNESS, 'ethereum-uniswap-v2-swap/1', V2_SWAP_TOPIC),
    ('evm:56', 'pancake-v2'): (BSC_SWAP_WITNESS, 'evm-v2-swap/2', V2_SWAP_TOPIC),
    ('evm:56', 'pancake-v3'): (BSC_SWAP_WITNESS, 'bsc-pancake-swaps/1', PANCAKE_V3_SWAP_TOPIC),
    **{(chain, protocol): (UNISWAP_V3_SWAP_WITNESSES[chain], 'op-stack-v2-v3-swaps/1', OP_STACK_V2_SWAP_TOPIC)
       for protocol, chain in OP_STACK_V2_PROBE_CHAINS.items()},
    **{(chain, 'uniswap-v3'): (endpoint, 'uniswap-v2-v3-swaps/1', UNISWAP_V3_SWAP_TOPIC)
       for chain, endpoint in UNISWAP_V3_SWAP_WITNESSES.items()},
}
V3_QUOTERS = {
    # QuoterV2 deployment and test amount in each pool token's base units.
    'evm:1': ('0x61ffe014ba17989e743c5f6cb21bf9697530b21e', (10**6, 10**15)),
    'evm:10': ('0x61ffe014ba17989e743c5f6cb21bf9697530b21e', (10**6, 10**15)),
    'evm:56': ('0xb048bbc1ee6b733fffcfb9e9cef7375518e25997', (10**18, 10**18)),
    'evm:137': ('0x61ffe014ba17989e743c5f6cb21bf9697530b21e', (10**15, 10**6)),
    'evm:8453': ('0x3d4e44eb1374240ce5f1b871ab261cd16335b76a', (10**15, 10**6)),
    'evm:42161': ('0x61ffe014ba17989e743c5f6cb21bf9697530b21e', (10**15, 10**6)),
    'evm:43114': ('0xbe0f5544ec67e9b3b2d979aaa43f18fd87e6257f', (10**15, 10**6)),
}
OP_STACK_V2_QUOTE_AMOUNTS = {'evm:8453': (10**16, 10**6), 'evm:10': (10**6, 10**15)}
BSC_STATE_WITNESS = 'https://bsc.nodereal.io'
OP_STATE_WITNESS = 'https://mainnet.optimism.io'
BASE_STATE_WITNESS = 'https://base.gateway.tenderly.co'
SWAP_WITNESS_FALLBACKS = {
    ('evm:10', 'uniswap-v3'): OP_STATE_WITNESS,
    ('evm:42161', 'uniswap-v3'): 'https://arbitrum.drpc.org',
    ('evm:10', 'velodrome-v2-volatile'): OP_STATE_WITNESS,
    ('evm:8453', 'aerodrome-v2-volatile'): BASE_STATE_WITNESS,
}
AVALANCHE_RECEIPT_WITNESS = 'https://avalanche-c-chain-rpc.publicnode.com'
MAX_WINDOW_SECONDS = 1800
MAX_FINALIZED_ANCESTRY_HEADERS = 128
FINALIZED_ANCESTRY_CHAINS = {'evm:1', 'evm:56', 'evm:137', 'evm:43114'}
L2_FINALIZED_ANCESTRY_CHAINS = {'evm:10', 'evm:8453', 'evm:42161'}
MAX_L2_FINALIZED_ANCESTRY_HEADERS = 4096
MAX_FINALIZED_ANCESTRY_BYTES = 128 << 20
FINALIZED_ANCESTRY_TIMEOUT = 240
MAX_SWAP_WINDOW_BLOCKS = 256
SWAP_LOG_QUERY_BLOCKS = 64
MAX_POOL_WITNESS_CALLS = 4096
MAX_POOL_WITNESS_BYTES = 16 << 20


def capture_time_key(value):
    # Go archives store UTC RFC3339 timestamps with up to nine fractional digits.
    match = re.fullmatch(r'([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(?:\.([0-9]{1,9}))?Z', value)
    require(match is not None, 'PUBLIC_WINDOW_CAPTURE_TIME')
    seconds = datetime.strptime(match[1], '%Y-%m-%dT%H:%M:%S')
    return seconds, (match[2] or '').ljust(9, '0')


class FinalizedObservations:
    """Index the owner's sealed moving-tag observations by the full returned block reference."""

    def __init__(self, directory, chain, bounds):
        self.directory = directory
        self.chain = chain['key']
        self.providers = {provider_id(url) for url in chain['rpc_urls']}
        self.bounds = bounds
        self.lookahead = chain['native_proof']['max_lookahead']
        self.files = set()
        self.bytes = 0
        self.finalized = defaultdict(list)
        self.numbered = {}

    def scan(self):
        for path in self.directory.glob('*.raw'):
            if path in self.files:
                continue
            self.files.add(path)
            self.bytes += path.lstat().st_size
            require(len(self.files) <= self.bounds['max_records'] and self.bytes <= self.bounds['max_bytes'],
                    'PUBLIC_WINDOW_ARCHIVE_BUDGET')
            owner, payload, identity = sealed_payload(path, FILE_LIMIT, self.chain, with_capture_time=True)
            if (is_parlia_owner_artifact(owner, identity)
                    or owner['ProviderID'] in (STAGED_V1, STAGED_V2, STAGED_SETTLEMENT)):
                continue
            require(owner['ProviderID'] in self.providers, 'PUBLIC_WINDOW_ARCHIVE_PROVIDER')
            method, params, body, status = rpc_observation(owner, payload, identity, REPLAY_METHODS)
            if (status != 200 or method != 'eth_getBlockByNumber' or not isinstance(params, list) or len(params) != 2
                    or params[1] is not False or not isinstance(params[0], str)
                    or (params[0] != 'finalized' and not params[0].startswith('0x'))):
                continue
            try:
                reply = json.loads(body, object_pairs_hook=pairs)
            except (UnicodeDecodeError, json.JSONDecodeError):
                continue
            if (not isinstance(reply, dict) or reply.get('jsonrpc') != '2.0' or type(reply.get('id')) is not int
                    or reply['id'] != 1 or 'error' in reply or not isinstance(reply.get('result'), dict)):
                continue
            result = reply['result']
            block = dict(chain_key=self.chain, number_or_slot=int(result['number'], 16), hash=result['hash'],
                         parent_hash=result['parentHash'], timestamp_ms=int(result['timestamp'], 16) * 1000)
            observation = dict(block=block, provider_id=owner['ProviderID'], record_sha256=identity['sha256'],
                               response_sha256=sha(body), captured_at=identity['captured_at'])
            height = block['number_or_slot']
            if params[0] == 'finalized':
                settled = height
                if self.chain == 'evm:43114' and 'settledHeight' in result:
                    settled = int(result['settledHeight'], 16)
                require(0 <= height - settled <= self.lookahead, 'PUBLIC_WINDOW_FINALIZED_SETTLEMENT_BOUND')
                self.finalized[settled].append(observation)
            elif params[0] == hex(height):
                self.numbered.setdefault((owner['ProviderID'], height, block['hash']), observation)

    def find(self, snapshot):
        target = snapshot['reference']['block']
        heads = self.finalized.get(target['number_or_slot'], [])
        for head in sorted(heads, key=lambda row: (capture_time_key(row['captured_at']), row['provider_id'],
                                                 row['record_sha256'])):
            path = [head]
            block = head['block']
            while block['number_or_slot'] > target['number_or_slot']:
                ancestor = self.numbered.get((head['provider_id'], block['number_or_slot'] - 1, block['parent_hash']))
                if ancestor is None:
                    break
                path.append(ancestor)
                block = ancestor['block']
            if block == target:
                return path
        return None

    def successor(self, snapshot):
        if self.chain in L2_FINALIZED_ANCESTRY_CHAINS:
            limit = MAX_L2_FINALIZED_ANCESTRY_HEADERS
        elif self.chain in FINALIZED_ANCESTRY_CHAINS:
            limit = MAX_FINALIZED_ANCESTRY_HEADERS
        else:
            return None
        height = snapshot['reference']['block']['number_or_slot']
        return min((row for settled, rows in self.finalized.items() if settled >= height for row in rows
                    if 0 < row['block']['number_or_slot'] - height < limit),
                   key=lambda row: (row['block']['number_or_slot'], capture_time_key(row['captured_at']),
                                    row['provider_id'], row['record_sha256']), default=None)


class NumberedArchiveRPC(ArchiveRPC):
    def __init__(self, source, expected_chain='evm:1'):
        super().__init__(source, expected_chain)
        self.state_peer = None
        self.rerouted_state_requests = 0

    def add(self, path, method, params, body, status=200):
        if (method == 'eth_getBlockByNumber' and isinstance(params, list) and params
                and params[0] in ('latest', 'safe', 'finalized', 'pending')):
            return
        super().add(path, method, params, body, status)

    def result_digest(self, method, reply):
        if self.expected_chain == 'evm:56' and method == 'eth_getBlockByNumber' and isinstance(reply['result'], dict):
            # BSC upstreams vary the reported encoded size for identical blocks.
            # Replay verifies the native header, transaction and receipt commitments.
            reply = dict(reply, result={key: value for key, value in reply['result'].items() if key != 'size'})
        return super().result_digest(method, reply)

    def response_http(self, method, params):
        # The online owner may select the state provider before issuing a read.
        # Recover that selection using the exact hash-pinned request in the peer archive.
        if (self.state_peer is not None and method in ('eth_call', 'eth_getCode')
                and isinstance(params, list) and len(params) == 2 and isinstance(params[1], dict)
                and set(params[1]) == {'blockHash', 'requireCanonical'}
                and params[1]['requireCanonical'] is True
                and isinstance(params[1]['blockHash'], str)
                and re.fullmatch(r'0x[0-9a-f]{64}', params[1]['blockHash'])):
            key = method, canonical(params)
            if key not in self.index and key not in self.fallbacks and key in self.state_peer.index:
                response = ArchiveRPC.response_http(self.state_peer, method, params)
                with self.lock:
                    self.rerouted_state_requests += 1
                return response
        return super().response_http(method, params)


def loopback_rpc(url):
    parsed = urlsplit(url)
    if parsed.scheme != 'http' or parsed.username is not None or parsed.hostname is None:
        return False
    try:
        return ip_address(parsed.hostname).is_loopback
    except ValueError:
        return False


def window_rpc(url, method, params):
    if not loopback_rpc(url):
        return rpc(url, method, params)

    def exchange(url, request, method):
        return json.loads(rpc_wire(url, request, method, loopback=True), object_pairs_hook=pairs)

    return rpc(url, method, params, exchange=exchange)


def avalanche_node_rpc(base):
    parsed = urlsplit(base)
    require(parsed.hostname and parsed.username is None and parsed.path in ('', '/') and not parsed.query
            and not parsed.fragment and (parsed.scheme == 'https' or loopback_rpc(base)), 'AVALANCHE_NODE_URL')
    base = f'{parsed.scheme}://{parsed.netloc}'
    info = base + '/ext/info'
    network = window_rpc(info, 'info.getNetworkID', {})
    require(isinstance(network, dict) and str(network.get('networkID')) == '1', 'AVALANCHE_NODE_NETWORK')
    for alias in ('P', 'C'):
        status = window_rpc(info, 'info.isBootstrapped', {'chain': alias})
        require(isinstance(status, dict) and status.get('isBootstrapped') is True,
                f'AVALANCHE_NODE_NOT_BOOTSTRAPPED_{alias}')
    endpoint = base + '/ext/bc/C/rpc'
    require(window_rpc(endpoint, 'eth_chainId', []) == '0xa86a', 'AVALANCHE_NODE_CHAIN')
    return endpoint


def config_for(target, rpc_urls=None, *, node_rpc_url=None, uniswap_v3_state_proof=False,
               pancake_v2_state_proof=False, pancake_v3_state_proof=False, op_stack_v2_state_proof=False):
    config = json.loads((ROOT / target['owner'] / 'config/config-dev.yaml').read_bytes())
    base, = config['chains']
    chain = probe_owner_chain(base, target)
    if chain['key'] == 'evm:1':
        # dRPC serves the finalized account proof. PublicNode's proof window
        # can exclude finalized heights, but it can witness the body and receipts.
        chain['rpc_urls'] = ['https://eth.drpc.org', 'https://ethereum-rpc.publicnode.com']
        chain['rpc_rate_limit'] = dict(requests_per_second=4, burst=2, max_wait_ms=3000)
        chain['rpc_retry'] = dict(max_attempts=4, base_backoff_ms=300, max_backoff_ms=2000, attempt_timeout_ms=5000)
    if chain['key'] == 'evm:56':
        chain['rpc_retry'] = dict(max_attempts=3, base_backoff_ms=100, max_backoff_ms=250)
    pool, = chain['pools']
    if pool['protocol'] == 'pancake-v3':
        chain['pancake_v3_journal'] = True
    if pool['protocol'] == 'uniswap-v3' and chain['key'] in UNISWAP_V3_SWAP_WITNESSES:
        chain['uniswap_v3_journal'] = True
    if uniswap_v3_state_proof:
        factory_code = target['public_pool_probe'].get('factory_runtime_sha256', '')
        require(pool['protocol'] == 'uniswap-v3' and re.fullmatch('[0-9a-f]{64}', factory_code),
                'PUBLIC_WINDOW_UNISWAP_V3_STATE_PROOF_SCOPE')
        chain['uniswap_v3_state_proof'] = True
        pool['v3']['expected_factory_code_sha256'] = factory_code
    if pancake_v2_state_proof:
        require(chain['key'] == 'evm:56' and pool['protocol'] == 'pancake-v2',
                'PUBLIC_WINDOW_PANCAKE_V2_STATE_PROOF_SCOPE')
        chain['pancake_v2_state_proof'] = True
    if pancake_v3_state_proof:
        require(chain['key'] == 'evm:56' and pool['protocol'] == 'pancake-v3',
                'PUBLIC_WINDOW_PANCAKE_V3_STATE_PROOF_SCOPE')
        chain['pancake_v3_state_proof'] = True
    if pool['protocol'] in OP_STACK_V2_PROBE_CHAINS:
        chain['op_stack_swap_journal'] = True
        chain['rpc_retry'] = dict(max_attempts=4, base_backoff_ms=300, max_backoff_ms=2000, attempt_timeout_ms=6000)
    if op_stack_v2_state_proof:
        require(OP_STACK_V2_PROBE_CHAINS.get(pool['protocol']) == chain['key'],
                'PUBLIC_WINDOW_OP_STACK_V2_STATE_PROOF_SCOPE')
        chain['op_stack_v2_state_proof'] = True
    if chain['key'] in V3_MULTICALL and 'v3' in pool:
        chain.setdefault('rpc_retry', dict(max_attempts=4, base_backoff_ms=300, max_backoff_ms=2000))
        pool['v3'].pop('tick_read_batch_size', None)
        pool['v3']['tick_read_multicall'] = True
    if chain['key'] == 'evm:43114':
        chain['rpc_urls'] = [AVALANCHE_RECEIPT_WITNESS,
                             'https://api.avax.network/ext/bc/C/rpc']
        chain['rpc_rate_limit'] = dict(requests_per_second=6, burst=3, max_wait_ms=3000)
        chain['rpc_retry'] = dict(max_attempts=4, base_backoff_ms=250, max_backoff_ms=1200, attempt_timeout_ms=3500)
        for pool in chain['pools']:
            if 'v3' in pool:
                pool['v3']['tick_read_concurrency'] = 2
    if rpc_urls is not None:
        chain['rpc_urls'] = rpc_urls
    if node_rpc_url is not None:
        require(chain['key'] == 'evm:43114' and rpc_urls is None, 'AVALANCHE_NODE_SCOPE')
        chain['rpc_urls'] = [node_rpc_url, AVALANCHE_RECEIPT_WITNESS]
    require(len(set(chain['rpc_urls'])) == 2 and all(
                url.startswith('https://') or (url == node_rpc_url and loopback_rpc(url)) for url in chain['rpc_urls'])
            and chain['confirmation_tag'] == 'finalized' and not chain.get('proof_rpc_url'), 'PUBLIC_WINDOW_CONFIG')
    config['chains'] = [chain]
    # Sample short finalized tails even on chains whose blocks arrive sub-second.
    config['journal']['poll_interval_ms'] = {'evm:1': 12000, 'evm:43114': 1000}.get(chain['key'], 2000)
    config['journal']['raw_evidence'] = dict(max_bytes=512 << 20, max_records=8192,
                                             max_record_bytes=4 * config['journal']['max_payload_bytes'] + 16384)
    return config, chain


def state_witness(chain):
    primary, secondary = chain['rpc_urls']
    # check_snapshot tries the URLs in reverse order and reports the one used.
    v3_witness = {'evm:10': (OP_STATE_WITNESS, 4), 'evm:8453': (BASE_STATE_WITNESS, 1),
                  'evm:43114': ('https://avalanche.gateway.tenderly.co', 1)}.get(chain['key'])
    v3 = chain['pools'][0].get('v3') if chain.get('pools') else None
    use_multicall = (chain['key'] in V3_MULTICALL and v3 is not None
                     and (chain['key'] != 'evm:137' or v3.get('tick_read_multicall')))
    if v3 is not None and (v3_witness is not None or use_multicall):
        scope = copy.deepcopy(chain)
        scope['rpc_urls'] = [secondary]
        config = scope['pools'][0]['v3']
        if v3_witness is not None:
            witness, config['tick_read_batch_size'] = v3_witness
            if witness not in (primary, secondary):
                scope['rpc_urls'].append(witness)
        if use_multicall:
            config['multicall_witness'] = chain['key']
            if chain['key'] == 'evm:137':
                witness = UNISWAP_V3_SWAP_WITNESSES[chain['key']]
                if witness not in (primary, secondary):
                    scope['rpc_urls'].append(witness)
        return scope
    urls = [secondary]
    if chain['key'] == 'evm:56':
        for fallback in (BSC_STATE_WITNESS, BSC_SWAP_WITNESS):
            if fallback not in (primary, secondary):
                urls.insert(0, fallback)
    return dict(chain, rpc_urls=urls)


def check_window_pool(target, witness, snapshot, max_age_ms):
    if not target.get('public_pool_probe'):
        return check_snapshot(target, witness, snapshot, max_age_ms, verify_v3_ticks=True)

    records = defaultdict(list)
    total = 0

    def record(url, request, method):
        nonlocal total
        entries = records[url]
        require(len(entries) < MAX_POOL_WITNESS_CALLS, 'PUBLIC_WINDOW_POOL_WITNESS_BUDGET')
        total += len(canonical(request).encode())
        require(total <= MAX_POOL_WITNESS_BYTES, 'PUBLIC_WINDOW_POOL_WITNESS_BUDGET')
        try:
            raw = rpc_wire(url, request, method)
        except (ValueError, subprocess.TimeoutExpired):
            entries.append(dict(request=request, response=None, response_sha256=None))
            raise
        total += len(raw)
        require(total <= MAX_POOL_WITNESS_BYTES, 'PUBLIC_WINDOW_POOL_WITNESS_BUDGET')
        entries.append(dict(request=request, response=raw.decode('utf-8'), response_sha256=sha(raw)))
        return json.loads(raw, object_pairs_hook=pairs)

    checked = check_snapshot(target, witness, snapshot, max_age_ms, verify_v3_ticks=True, exchange=record)
    if records:
        checked['rpc_records'] = records[checked['rpc']]
    return checked


def verify_pool_witness(target, chain, check, records):
    witness = state_witness(chain)
    endpoint = check['rpc']
    require(endpoint in witness['rpc_urls'] and isinstance(records, list)
            and 0 < len(records) <= MAX_POOL_WITNESS_CALLS,
            'PUBLIC_WINDOW_POOL_WITNESS_SOURCE')
    total = 0
    for entry in records:
        require(isinstance(entry, dict) and set(entry) == {'request', 'response', 'response_sha256'},
                'PUBLIC_WINDOW_POOL_WITNESS_RESPONSE')
        request = entry['request']
        total += len(canonical(request).encode())
        raw = entry['response']
        if raw is None:
            require(entry['response_sha256'] is None and isinstance(request, dict)
                    and request.get('method') == 'eth_getBlockByNumber'
                    and request.get('params') == ['0x0', False], 'PUBLIC_WINDOW_POOL_WITNESS_UNAVAILABLE')
        else:
            require(isinstance(raw, str), 'PUBLIC_WINDOW_POOL_WITNESS_RESPONSE')
            data = raw.encode()
            total += len(data)
            require(entry['response_sha256'] == sha(data), 'PUBLIC_WINDOW_POOL_WITNESS_RESPONSE')
        require(total <= MAX_POOL_WITNESS_BYTES, 'PUBLIC_WINDOW_POOL_WITNESS_BUDGET')

    seen = 0

    def recorded_reply(url, request, _method):
        nonlocal seen
        if url != endpoint or seen == len(records) or records[seen]['request'] != request:
            raise RuntimeError('PUBLIC_WINDOW_POOL_WITNESS_REQUEST')
        raw = records[seen]['response']
        seen += 1
        if raw is None:
            raise ValueError('archived genesis lookup unavailable')
        return json.loads(raw, object_pairs_hook=pairs)

    result = check_public_pool(target, check['block'], [endpoint], witness['pools'][0].get('v3'),
                               exchange=recorded_reply)
    result.update(parser=target['owner'], pools=[result['pool']])
    if result['protocol'] in V3_PROBE_PROTOCOLS:
        result['initialized_ticks'] = len(result['contract_state']['ticks'])
    require(seen == len(records) and result == check, 'PUBLIC_WINDOW_POOL_WITNESS_PROJECTION')


def fact_decoder_base(version):
    for suffix in ('+cl-journal/1', '+cl-initialize/1', '+cl-swap-state/1', '+cl-liquidity/1', '+pair-liquidity/1'):
        version = version.removesuffix(suffix)
    return version


def snapshot_with_original_source(snapshot):
    """Compare RPC replay state using the source string wrapped by the owner receipt."""
    source = snapshot.get('source')
    if not isinstance(source, str) or not source.lstrip().startswith('{'):
        return snapshot
    try:
        envelope = json.loads(source, object_pairs_hook=pairs)
    except json.JSONDecodeError:
        return snapshot
    if envelope.get('kind') != PARLIA_OWNER_EVIDENCE:
        return snapshot
    require(snapshot['reference']['block']['chain_key'] == 'evm:56'
            and set(envelope) == {'version', 'kind', 'original_source', 'trust_root', 'evidence_sha256', 'archive_id'}
            and type(envelope['version']) is int and envelope['version'] == 1
            and isinstance(envelope['original_source'], str)
            and isinstance(envelope['trust_root'], str) and re.fullmatch(r'0x[0-9a-f]{64}', envelope['trust_root'])
            and all(isinstance(envelope[key], str) and re.fullmatch(r'[0-9a-f]{64}', envelope[key])
                    for key in ('evidence_sha256', 'archive_id')), 'PUBLIC_WINDOW_PARLIA_SOURCE')
    return dict(snapshot, source=envelope['original_source'])


def verify_journal(first, last, records, minimum):
    start = first['reference']
    require(start['journal_seq'] == 1 and len(records) > minimum and records[0]['kind'] == 'ONLINE_BASELINE_COMMIT'
            and records[0]['reference'] == start and records[0]['pools'] == first['pools'], 'PUBLIC_WINDOW_BASELINE')
    previous = start
    for index, record in enumerate(records):
        ref = record['reference']
        block = ref['block']
        if index:
            prior = previous['block']
            facts = record.get('normalized_facts') or {}
            blocks = [block]
            decoder = fact_decoder_base(facts.get('decoder_version', ''))
            if block['chain_key'] == 'evm:43114' and decoder in (
                'avalanche-settled-swaps/1', 'avalanche-lfj-v21-settled-swaps/1', 'avalanche-lfj-v21-settled-swaps/2',
            ):
                blocks = [fact['block'] for fact in facts['blocks']]
                require(1 <= len(blocks) <= 128 and blocks[-1] == block and not facts.get('reverted_blocks'),
                        'PUBLIC_WINDOW_JOURNAL_DISCONTINUITY')
            for member in blocks:
                require(member['chain_key'] == prior['chain_key'] and member['number_or_slot'] == prior['number_or_slot'] + 1
                        and member['parent_hash'] == prior['hash'], 'PUBLIC_WINDOW_JOURNAL_DISCONTINUITY')
                prior = member
            require(record['kind'] == 'BLOCK_COMMIT'
                    and ref == dict(previous, block=block, journal_seq=previous['journal_seq'] + 1),
                    'PUBLIC_WINDOW_JOURNAL_DISCONTINUITY')
        record_id = f"{block['chain_key']}/{ref['online_generation']}/{ref['journal_seq']}"
        require(record['record_id'] == record_id and re.fullmatch('[0-9a-f]{64}', record['payload_hash']),
                'PUBLIC_WINDOW_RECORD_IDENTITY')
        previous = ref
    expected = dict(snapshot_with_original_source(first), reference=previous, pools=records[-1]['pools'])
    require(snapshot_with_original_source(last) == expected, 'PUBLIC_WINDOW_FINAL_SNAPSHOT')


def read_journal(read, path, last):
    records = []
    end = last['reference']['journal_seq']
    while len(records) < end:
        batch = read(f'{path}/journal?after={len(records)}')
        require(isinstance(batch, list) and batch, 'PUBLIC_WINDOW_JOURNAL_UNAVAILABLE')
        records.extend(batch[:end - len(records)])
    return records


def parser_log_tail(log):
    size = log.seek(0, 2)
    log.seek(max(0, size - 2048))
    return log.read(2048).decode(errors='replace')


def quote_requests(target, *, exact_out=True):
    pool = target['public_pool_probe']
    amounts = (10**18, 10**18)
    if pool['protocol'] in V3_PROBE_PROTOCOLS:
        _, amounts = V3_QUOTERS[target['chain_key']]
    elif pool['protocol'] in OP_STACK_V2_PROBE_CHAINS:
        amounts = OP_STACK_V2_QUOTE_AMOUNTS[target['chain_key']]
    tokens = (pool['token0'], pool['token1'])
    for direction in range(2):
        sell, buy = tokens[direction], tokens[1 - direction]
        base = dict(chainKey=target['chain_key'], sellToken=sell, buyToken=buy, verification='FAST', slippageBps=50)
        yield dict(base, kind='EXACT_IN', sellAmount=str(amounts[direction]))
        if exact_out:
            yield dict(base, kind='EXACT_OUT', buyAmount=str(amounts[1 - direction]), maxSellAmount=str(10**30))


def verify_quotes(target, record, quotes, *, exact_out=True, quoter_amounts=None):
    probe = target['public_pool_probe']
    pool, = record['pools']
    require(pool['pool_id'] == probe['pool'], 'PUBLIC_WINDOW_QUOTE_POOL')
    requests = list(quote_requests(target, exact_out=exact_out))
    require(len(quotes) == len(requests), 'PUBLIC_WINDOW_QUOTE_COVERAGE')
    scale = probe['fee_denominator']
    fee_factor = scale - probe['fee_numerator']
    reserves = {probe['token0']: int(pool['reserve0']), probe['token1']: int(pool['reserve1'])}
    requires_contract = probe['protocol'] in V3_PROBE_PROTOCOLS or probe['protocol'] in OP_STACK_V2_PROBE_CHAINS
    require((quoter_amounts is not None) == requires_contract, 'PUBLIC_WINDOW_QUOTER_REQUIRED')
    for index, (request, quote) in enumerate(zip(requests, quotes)):
        kind = request['kind']
        require(quote['snapshotRef'] == record['reference'] and quote['chainKey'] == target['chain_key']
                and quote['kind'] == kind and quote['estimateOnly'] is True, 'PUBLIC_WINDOW_QUOTE_SNAPSHOT')
        route, = quote['routes']
        path = route['path'] if kind == 'EXACT_IN' else route
        edge, = path['edges']
        require(edge['pool_id'] == probe['pool'] and edge['protocol'] == probe['protocol']
                and path['tokens'] == [request['sellToken'], request['buyToken']]
                and edge['zero_for_one'] is (request['sellToken'] == probe['token0'])
                and edge['to'] == request['buyToken'], 'PUBLIC_WINDOW_QUOTE_ROUTE')
        reserve_in, reserve_out = reserves[request['sellToken']], reserves[request['buyToken']]
        if kind == 'EXACT_IN':
            amount = int(request['sellAmount'])
            with_fee = amount * fee_factor
            expected = (quoter_amounts[index] if quoter_amounts is not None else
                        with_fee * reserve_out // (reserve_in * scale + with_fee))
            require(quote['consumedIn'] == str(amount) and quote['grossBuyAmount'] == str(expected)
                    and quote['refund'] == '0', 'PUBLIC_WINDOW_QUOTE_AMOUNT')
            require(route['amount_in'] == str(amount) and route['amount_out'] == str(expected),
                    'PUBLIC_WINDOW_QUOTE_ROUTE_AMOUNT')
        else:
            amount = int(request['buyAmount'])
            if quoter_amounts is None:
                require(reserve_out > amount, 'PUBLIC_WINDOW_QUOTE_RESERVE')
                expected = reserve_in * amount * scale // ((reserve_out - amount) * fee_factor) + 1
            else:
                expected = quoter_amounts[index]
            require(quote['buyAmount'] == str(amount) and quote['requiredSellAmount'] == str(expected)
                    and quote['grossBuyAmount'] == str(amount), 'PUBLIC_WINDOW_QUOTE_AMOUNT')
            maximum = int(request['maxSellAmount'])
            require(expected <= maximum and route['amount_in'] == str(expected)
                    and route['amount_out'] == str(amount), 'PUBLIC_WINDOW_QUOTE_ROUTE_AMOUNT')
            if 'inputBudget' in quote:
                require(quote['inputBudget'] == request['maxSellAmount']
                        and quote['maxSellAmount'] == request['maxSellAmount']
                        and quote['unusedInputBudget'] == str(maximum - expected)
                        and quote['refund'] == '0', 'PUBLIC_WINDOW_QUOTE_INPUT_BUDGET')


def v3_quote_amounts(target, block, read, *, bind_pool=False, pin_hash=False):
    probe = target['public_pool_probe']
    quoter, _ = V3_QUOTERS[target['chain_key']]
    tag = hex(block['number_or_slot'])
    anchor = dict(blockHash=block['hash'], requireCanonical=True) if pin_hash else tag

    def check_block():
        header = read('eth_getBlockByNumber', [tag, False])
        require(header['number'] == tag and header['hash'] == block['hash']
                and header['parentHash'] == block['parent_hash']
                and int(header['timestamp'], 16) * 1000 == block['timestamp_ms'], 'PUBLIC_WINDOW_QUOTER_BLOCK')

    check_block()
    factory = read('eth_call', [dict(to=quoter, data='0xc45a0155'), anchor])
    require(factory == '0x' + probe['factory'][2:].zfill(64), 'PUBLIC_WINDOW_QUOTER_FACTORY')
    if bind_pool or probe['protocol'] == 'pancake-v3':
        data = (f"0x1698ee82{probe['token0'][2:]:0>64}{probe['token1'][2:]:0>64}"
                f"{probe['fee_numerator']:064x}")
        pool = read('eth_call', [dict(to=probe['factory'], data=data), anchor])
        require(pool == '0x' + probe['pool'][2:].zfill(64), 'PUBLIC_WINDOW_QUOTER_POOL')
    amounts = []
    for request in quote_requests(target):
        exact_in = request['kind'] == 'EXACT_IN'
        selector = '0xc6a5026a' if exact_in else '0xbd21704a'
        amount = int(request['sellAmount' if exact_in else 'buyAmount'])
        data = (selector + request['sellToken'][2:].zfill(64) + request['buyToken'][2:].zfill(64)
                + f"{amount:064x}{probe['fee_numerator']:064x}{0:064x}")
        response = read('eth_call', [dict(to=quoter, data=data), anchor])
        require(isinstance(response, str) and re.fullmatch('0x[0-9a-f]{256}', response)
                and int(response[:66], 16) > 0, 'PUBLIC_WINDOW_QUOTER_AMOUNT')
        amounts.append(int(response[:66], 16))
    check_block()
    return amounts


def op_stack_v2_quote_amounts(target, block, quotes, read):
    requests = list(quote_requests(target))
    require(len(quotes) == len(requests), 'PUBLIC_WINDOW_QUOTE_COVERAGE')
    pool = target['public_pool_probe']['pool']
    anchor = dict(blockHash=block['hash'], requireCanonical=True)

    def call(address, data):
        return read('eth_call', [dict(to=address, data=data), anchor])

    amounts = []
    for request, quote in zip(requests, quotes):
        sell = request['sellToken']
        if request['kind'] == 'EXACT_IN':
            gross = pool_amount_out(call, pool, int(request['sellAmount']), sell)
            require(gross > 0, 'PUBLIC_WINDOW_OP_STACK_V2_QUOTE_AMOUNT')
            amounts.append(gross)
        else:
            required = quote.get('requiredSellAmount')
            require(isinstance(required, str) and re.fullmatch(r'[1-9][0-9]{0,77}', required),
                    'PUBLIC_WINDOW_OP_STACK_V2_QUOTE_INPUT')
            required = int(required)
            target_out = int(request['buyAmount'])
            require(pool_amount_out(call, pool, required - 1, sell) < target_out
                    <= pool_amount_out(call, pool, required, sell), 'PUBLIC_WINDOW_OP_STACK_V2_INPUT_BOUNDARY')
            amounts.append(required)
    return amounts


def capture_quote_observations(endpoint, verify):
    records = []

    def exchange(url, request, method):
        raw = rpc_wire(url, request, method)
        require(len(raw) <= 64 << 10, 'PUBLIC_WINDOW_QUOTER_BUDGET')
        response = json.loads(raw, object_pairs_hook=pairs)
        records.append(dict(request=request, response=response))
        return response

    verify(lambda method, params: rpc(endpoint, method, params, exchange=exchange))
    return records


def replay_quote_observations(observations, count, verify):
    require(isinstance(observations, list) and len(observations) == count, 'PUBLIC_WINDOW_QUOTER_COVERAGE')
    records = iter(observations)

    def exchange(_endpoint, request, _method):
        observation = next(records)
        require(observation['request'] == request, 'PUBLIC_WINDOW_QUOTER_REQUEST')
        return observation['response']

    return verify(lambda method, params: rpc('', method, params, exchange=exchange))


def capture_v3_quoter(target, block, endpoint, *, bind_pool=False, pin_hash=False):
    return capture_quote_observations(endpoint, lambda read: v3_quote_amounts(
        target, block, read, bind_pool=bind_pool, pin_hash=pin_hash))


def capture_window_quote_batch(target, reference, quotes, primary, sources, *, pin_hash=False):
    protocol = target['public_pool_probe']['protocol']
    block = reference['block']
    evidence = dict(snapshot_ref=reference, quotes=quotes)
    if sources is not None:
        require(valid_quoter_sources(sources), 'PUBLIC_WINDOW_QUOTER_SOURCES')

        def capture_quotes(url):
            if protocol in OP_STACK_V2_PROBE_CHAINS:
                return capture_quote_observations(url, lambda read: op_stack_v2_quote_amounts(
                    target, block, quotes, read))
            return capture_v3_quoter(target, block, url, bind_pool=True, pin_hash=pin_hash)

        with ThreadPoolExecutor(max_workers=2) as workers:
            evidence['quoter_observations'] = dict(zip(sources, workers.map(capture_quotes, sources)))
        evidence['quoter_rpc_urls'] = sources
        if pin_hash and protocol in V3_PROBE_PROTOCOLS:
            evidence['quoter_hash_pinned'] = True
    elif protocol in V3_PROBE_PROTOCOLS:
        evidence['quoter_observations'] = capture_v3_quoter(target, block, primary)
    return evidence


def replay_v3_quoter(target, block, observations, *, bind_pool=False, pin_hash=False):
    count = 8 if bind_pool or target['public_pool_probe']['protocol'] == 'pancake-v3' else 7
    return replay_quote_observations(observations, count, lambda read: v3_quote_amounts(
        target, block, read, bind_pool=bind_pool, pin_hash=pin_hash))


def valid_quoter_sources(urls):
    if not isinstance(urls, list) or len(urls) != 2 or not all(isinstance(url, str) for url in urls):
        return False
    try:
        endpoints = [urlsplit(url) for url in urls]
    except ValueError:
        return False
    return (all(url.scheme == 'https' and url.hostname and url.username is None and not url.fragment
                for url in endpoints) and endpoints[0].hostname != endpoints[1].hostname)


def start_quote_router(stack, binary, owner):
    directory = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix='xone-public-window-router-')))
    owner_chain, = owner['chains']
    fields = ('key', 'owner_service', 'assignment_version', 'genesis_hash', 'confirmation_tag', 'auto_reorg_window')
    chain = {field: owner_chain[field] for field in fields}
    chain.update(rpc_urls=[], pools=[])
    source = f"http://{owner['api']['listen']}"
    freshness = owner['startup']['max_baseline_age_ms']
    config = service_config('dex-router', directory, '', 0)
    config['service']['mode'] = 'rpc'
    config['chains'] = [chain]
    config['startup']['max_baseline_age_ms'] = freshness
    config['history']['enabled'] = False
    config['control'].update(backend='disabled', dsn_file='', instance_id='public-window-router')
    config['journal'].update(transport='http-development', source_urls=[source], poll_interval_ms=250,
                             source_auth_tokens={source: owner['api']['auth_token']})
    config['routing'].update(max_hops=1, max_splits=1, max_state_age_ms=freshness, route_activation_cost='0')
    router, _, log = stack.enter_context(owner_process(binary, config, directory))
    return router, log, config['api']


def observe_quotes(target, record, router, log, api, *, exact_out=True):
    if router.poll() is not None:
        raise RuntimeError(f'public EVM Router exited {router.returncode} {parser_log_tail(log)}')
    quotes = []
    for request in quote_requests(target, exact_out=exact_out):
        path = '/v1/quote' if request['kind'] == 'EXACT_IN' else '/v1/quote-exact-out'
        reply = read_http(f"http://{api['listen']}{path}", api['auth_token'], request)
        if reply['status'] in (None, 503):
            return None
        require(reply['status'] == 200, f"PUBLIC_WINDOW_QUOTE_REJECTED {request['kind']} {str(reply)[:400]}")
        quote = reply['body']
        if quote['snapshotRef'] != record['reference']:
            return None
        quotes.append(quote)
    return quotes


def op_stack_v2_replay_amounts(target, record):
    pool, = record['pools']
    reserves = {pool['token0']: int(pool['reserve0']), pool['token1']: int(pool['reserve1'])}
    fee = pool['fee_numerator']
    require(pool['fee_denominator'] == 10000 and 0 <= fee <= 300 and min(reserves.values()) > 0,
            'PUBLIC_WINDOW_OP_STACK_V2_REPLAY_RESERVES')
    amounts = []
    for request in quote_requests(target):
        reserve_in, reserve_out = reserves[request['sellToken']], reserves[request['buyToken']]
        if request['kind'] == 'EXACT_IN':
            amount = int(request['sellAmount'])
            net = amount - amount * fee // 10000
            amounts.append(net * reserve_out // (reserve_in + net))
        else:
            amounts.append(volatile_minimum_input(reserve_in, reserve_out, int(request['buyAmount']), fee))
    return amounts


def replay_window_router(binary, target, config, online, checks):
    records = online['records']
    protocol = target['public_pool_probe']['protocol']
    op_stack = protocol in OP_STACK_V2_PROBE_CHAINS
    require(checks and (not op_stack or len(records) <= MAX_SWAP_WINDOW_BLOCKS + 1),
            'PUBLIC_WINDOW_ROUTER_REPLAY_SCOPE')
    path = f"/internal/chains/{target['chain_key']}"
    token = secrets.token_urlsafe(32)
    visible = 0

    class JournalHandler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.headers.get('Authorization') != f'Bearer {token}':
                self.send_error(401)
                return
            index = visible
            if self.path == f'{path}/baseline':
                payload = online['first']
            elif match := re.fullmatch(re.escape(path) + r'/journal\?after=([0-9]{1,20})', self.path):
                payload = records[int(match[1]):index + 1]
            else:
                self.send_error(404)
                return
            raw = json.dumps(payload).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def log_message(self, _format, *_args):
            pass

    with ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), JournalHandler))
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        stack.callback(worker.join)
        stack.callback(server.shutdown)
        oldest = records[0]['reference']['block']['timestamp_ms']
        # Keep the archived timestamps and allow enough time for the isolated replay.
        age = max(config['startup']['max_baseline_age_ms'], int(time.time() * 1000) - oldest + 60000)
        owner = dict(config, startup=dict(config['startup'], max_baseline_age_ms=age),
                     api=dict(listen=f'127.0.0.1:{server.server_port}', auth_token=token))
        router = start_quote_router(stack, binary, owner)
        total = 0
        verified_blocks = []
        for visible, record in enumerate(records):
            expected = checks.get(record['reference']['journal_seq'])
            verify_amounts = expected is not None or op_stack
            exact_out = expected is None or len(expected) == 4
            deadline = time.monotonic() + 10
            while True:
                if verify_amounts:
                    quotes = observe_quotes(target, record, *router, exact_out=exact_out)
                    if quotes is not None:
                        break
                else:
                    process, log, api = router
                    if process.poll() is not None:
                        raise RuntimeError(f'public EVM Router exited {process.returncode} {parser_log_tail(log)}')
                    reply = read_http(f"http://{api['listen']}/v1/quote-options", api['auth_token'])
                    if reply['status'] == 200 and any(
                            chain.get('ready') and chain.get('snapshotRef') == record['reference']
                            for chain in reply['body']['chains']):
                        break
                require(time.monotonic() < deadline,
                        f"PUBLIC_WINDOW_ROUTER_REPLAY_TIMEOUT seq={record['reference']['journal_seq']}")
                time.sleep(0.1)
            if not verify_amounts:
                continue
            amounts = None
            if expected is not None and (op_stack or protocol in V3_PROBE_PROTOCOLS):
                amounts = [int(row['sell_amount' if row['kind'] == 'EXACT_OUT' else 'gross_buy_amount'])
                           for row in expected]
            elif op_stack:
                amounts = op_stack_v2_replay_amounts(target, record)
            verify_quotes(target, record, quotes, exact_out=exact_out, quoter_amounts=amounts)
            total += len(quotes)
            verified_blocks.append(dict(
                snapshot_ref=record['reference'],
                amounts=[
                    dict(kind=quote['kind'], gross_buy_amount=quote['grossBuyAmount'],
                         sell_amount=quote.get('requiredSellAmount', quote.get('consumedIn')))
                    for quote in quotes
                ],
            ))
    return dict(blocks=len(verified_blocks), quotes=total, journal_commits=len(records) - 1,
                verified_blocks=verified_blocks)


def capture(binary, config, target, directory, minimum, timeout, require_swaps=False, quote_binary=None,
            quote_blocks=1):
    chain, = config['chains']
    witness = state_witness(chain)
    path = f"/internal/chains/{chain['key']}"
    first = None
    current = None
    checked_sequence = 0
    quote_batches = {}
    with owner_process(binary, config, directory) as (process, read, log), ExitStack() as stack:
        router = start_quote_router(stack, quote_binary, config) if quote_binary is not None else None
        archive = Path(config['state']['path']) / 'raw-evidence' / chain['key'].replace(':', '-')
        heads = FinalizedObservations(archive, chain, config['journal']['raw_evidence'])
        deadline = time.monotonic() + 150
        while process.poll() is None and time.monotonic() < deadline:
            try:
                current = read(f'{path}/baseline')
            except (urllib.error.URLError, TimeoutError, ConnectionError):
                time.sleep(0.6)
                continue
            if first is None:
                first = current
                require(first['reference']['journal_seq'] == 1, 'PUBLIC_WINDOW_INITIAL_OWNER_BASELINE')
                heads.scan()
                require(heads.find(first) is not None, 'PUBLIC_WINDOW_INITIAL_FINALIZED_OBSERVATION')
                deadline = time.monotonic() + timeout
                first_check = check_window_pool(target, witness, first, config['startup']['max_baseline_age_ms'])
            distance = current['reference']['journal_seq'] - first['reference']['journal_seq']
            require(0 <= distance <= config['startup']['max_tail_blocks'], 'PUBLIC_WINDOW_TAIL_BOUND')
            if current['reference'] != dict(first['reference'], block=current['reference']['block'],
                                            journal_seq=current['reference']['journal_seq']):
                start = first['reference']
                actual = current['reference']
                raise ValueError(
                    f"PUBLIC_WINDOW_JOURNAL_DISCONTINUITY "
                    f"start_height={start['block']['number_or_slot']} start_generation={start['online_generation']} "
                    f"height={actual['block']['number_or_slot']} generation={actual['online_generation']} "
                    f"journal_seq={actual['journal_seq']} {parser_log_tail(log)}"
                )
            last_sequence = current['reference']['journal_seq']
            if router is not None and quote_blocks > 1 and last_sequence not in quote_batches:
                batch = observe_quotes(target, current, *router)
                if batch is not None:
                    quote_batches[last_sequence] = batch
                    quote_batches = {seq: quotes for seq, quotes in quote_batches.items()
                                     if seq > last_sequence - quote_blocks}
            if require_swaps:
                last_sequence = min(last_sequence, MAX_SWAP_WINDOW_BLOCKS + 1)
            if last_sequence > max(minimum, checked_sequence):
                heads.scan()
                records = read_journal(read, path, current)
                verify_journal(first, current, records, minimum)
                for sequence in range(last_sequence, max(minimum, checked_sequence), -1):
                    record = records[sequence - 1]
                    end = dict(first, reference=record['reference'], pools=record['pools'])
                    exact_witness = heads.find(end)
                    successor = None if exact_witness else heads.successor(end)
                    if not (exact_witness or successor):
                        continue
                    prefix = records[:sequence]
                    if not require_swaps or any(
                            block['swaps'] for record in prefix[1:]
                            for block in (record.get('normalized_facts') or {}).get('blocks', [])):
                        quotes = None
                        if router is not None:
                            if quote_blocks > 1:
                                sequences = range(sequence - quote_blocks + 1, sequence + 1)
                                if any(seq not in quote_batches for seq in sequences):
                                    break
                                quotes = [quote_batches[seq] for seq in sequences]
                            else:
                                quotes = observe_quotes(target, record, *router)
                            if quotes is None:
                                break
                        return first, end, prefix, first_check, successor, quotes
                    checked_sequence = sequence
                    break
            time.sleep(0.6)
        if current is None:
            raise RuntimeError(f"public EVM startup incomplete (exit {process.poll()}) {parser_log_tail(log)}")
        heads.scan()
        start, observed = first['reference'], current['reference']
        height = observed['block']['number_or_slot']
        commits = observed['journal_seq'] - start['journal_seq']
        newest_finalized = max(heads.finalized, default=None)
        raise RuntimeError(
            f"public EVM continuous journal incomplete (exit {process.poll()}) "
            f"start_height={start['block']['number_or_slot']} height={height} "
            f"generation={observed['online_generation']} commits={commits} minimum_commits={minimum} "
            f"highest_finalized_height={newest_finalized} current_finalized_witness={heads.find(current) is not None} "
            f"{parser_log_tail(log)}"
        )


def verify_replay(decoded, first, last, records, staged):
    require(decoded['initial_snapshot'] == snapshot_with_original_source(first)
            and decoded['final_snapshot'] == snapshot_with_original_source(last), 'PUBLIC_WINDOW_REPLAY_SNAPSHOT')
    require(decoded['initial_record'] == records[0], 'PUBLIC_WINDOW_REPLAY_BASELINE_RECORD')
    rows = decoded['rows']
    require(len(rows) == len(records) - 1, 'PUBLIC_WINDOW_REPLAY_COUNT')
    for row, record in zip(rows, records[1:]):
        block = record['reference']['block']
        for field in ('reference', 'kind', 'record_id', 'payload_hash'):
            require(row[field] == record[field], 'PUBLIC_WINDOW_REPLAY_JOURNAL')
        require(row.get('normalized_facts') == record.get('normalized_facts'), 'PUBLIC_WINDOW_REPLAY_FACT_BATCH')
        require(row['block'] == block and row['staged_sha256'] == staged.get((block['number_or_slot'], block['hash']))
                and re.fullmatch('[0-9a-f]{64}', row['staged_sha256'])
                and type(row['swap_count']) is int and row['swap_count'] >= 0, 'PUBLIC_WINDOW_REPLAY_STAGED_FACTS')
    return rows


def witness_swaps(target, records, *, owner_urls=()):
    probe = target['public_pool_probe']
    chain = target['chain_key']
    scope = chain, probe['protocol']
    witness = SWAP_WITNESSES.get(scope)
    require(witness is not None, 'V2_SWAP_WITNESS_SCOPE')
    endpoint, _, topic = witness
    fallback = SWAP_WITNESS_FALLBACKS.get(scope)
    if fallback is not None:
        owner_hosts = {urlsplit(url).hostname for url in owner_urls}
        if urlsplit(endpoint).hostname in owner_hosts and urlsplit(fallback).hostname not in owner_hosts:
            endpoint, fallback = fallback, endpoint
    first, last = (records[index]['reference']['block']['number_or_slot'] for index in (0, -1))
    require(2 <= last - first <= MAX_SWAP_WINDOW_BLOCKS, 'V2_SWAP_WITNESS_RANGE')

    def observe(url):
        logs = []
        for start in range(first + 1, last + 1, SWAP_LOG_QUERY_BLOCKS):
            end = min(last, start + SWAP_LOG_QUERY_BLOCKS - 1)
            rows = rpc(url, 'eth_getLogs', [dict(
                address=probe['pool'], topics=[topic], fromBlock=hex(start), toBlock=hex(end))])
            require(isinstance(rows, list), 'V2_SWAP_WITNESS_LOGS')
            logs.extend(rows)
        return dict(
            rpc=url,
            logs=logs,
            chain_id=rpc(url, 'eth_chainId', []),
            first_block=rpc(url, 'eth_getBlockByNumber', [hex(first), False]),
            last_block=rpc(url, 'eth_getBlockByNumber', [hex(last), False]),
        )

    try:
        observations = observe(endpoint)
    except (ValueError, subprocess.TimeoutExpired):
        if fallback is None:
            raise
        observations = observe(fallback)
    return verify_swap_witness(target, records, observations), observations


def verify_swap_witness(target, records, observations):
    probe = target['public_pool_probe']
    chain = target['chain_key']
    scope = chain, probe['protocol']
    witness = SWAP_WITNESSES.get(scope)
    require(witness is not None, 'V2_SWAP_WITNESS_SCOPE')
    primary, decoder_version, topic = witness
    endpoint = observations['rpc']
    fallback = SWAP_WITNESS_FALLBACKS.get(scope)
    require(endpoint == primary or fallback is not None and endpoint == fallback, 'V2_SWAP_WITNESS_PROVIDER')
    first, last = (records[index]['reference']['block'] for index in (0, -1))
    blocks = {record['reference']['block']['number_or_slot']: record['reference']['block'] for record in records[1:]}
    require(2 <= len(blocks) <= MAX_SWAP_WINDOW_BLOCKS and len(blocks) == len(records) - 1
            and first['chain_key'] == chain and all(block['chain_key'] == chain for block in blocks.values())
            and last['number_or_slot'] - first['number_or_slot'] == len(blocks), 'V2_SWAP_WITNESS_RANGE')
    logs = observations['logs']
    require(isinstance(logs, list) and logs, 'V2_SWAP_WITNESS_EMPTY')
    # The two owner RPCs already bind genesis and the native commitments.
    # Bind this log observation to that window by chain ID and both numbered
    # anchors. The public log endpoint need only serve the recent window.
    require(observations['chain_id'] == hex(int(chain.split(':')[1])), 'V2_SWAP_WITNESS_CHAIN')
    for anchor, raw in ((first, observations['first_block']), (last, observations['last_block'])):
        number = hex(anchor['number_or_slot'])
        require((raw['number'], raw['hash'], raw['parentHash'], int(raw['timestamp'], 16) * 1000)
                == (number, anchor['hash'], anchor['parent_hash'], anchor['timestamp_ms']), 'V2_SWAP_WITNESS_BLOCK')
    expected = defaultdict(list)
    concentrated = {}
    events = set()
    data_words = {V2_SWAP_TOPIC: 4, OP_STACK_V2_SWAP_TOPIC: 4, UNISWAP_V3_SWAP_TOPIC: 5, PANCAKE_V3_SWAP_TOPIC: 7}[topic]
    for log in logs:
        require(log['address'] == probe['pool'] and log['removed'] is False and len(log['topics']) == 3
                and log['topics'][0] == topic
                and all(re.fullmatch(r'0x0{24}[0-9a-f]{40}', topic) for topic in log['topics'][1:])
                and re.fullmatch(r'0x[0-9a-f]{64}', log['transactionHash'])
                and re.fullmatch(r'0x[0-9a-f]{' + str(64 * data_words) + r'}', log['data'])
                and all(re.fullmatch(r'0x(?:0|[1-9a-f][0-9a-f]*)', log[key])
                        for key in ('blockNumber', 'transactionIndex', 'logIndex')), 'V2_SWAP_WITNESS_LOG')
        height, tx, index = (int(log[key], 16) for key in ('blockNumber', 'transactionIndex', 'logIndex'))
        block = blocks.get(height)
        require(block and block['hash'] == log['blockHash'] and (height, index) not in events,
                'V2_SWAP_WITNESS_LOG_IDENTITY')
        events.add((height, index))
        words = [bytes.fromhex(log['data'][offset:offset+64]) for offset in range(2, len(log['data']), 64)]
        if topic in (UNISWAP_V3_SWAP_TOPIC, PANCAKE_V3_SWAP_TOPIC):
            tick_sign = bytes([255 if words[4][29] & 128 else 0])
            require(not any(words[2][:12]) and not any(words[3][:16])
                    and words[4][:29] == tick_sign * 29 and all(not any(word[:16]) for word in words[5:]),
                    'PANCAKE_V3_SWAP_WITNESS_ABI' if topic == PANCAKE_V3_SWAP_TOPIC else 'UNISWAP_V3_SWAP_WITNESS_ABI')
            delta0, delta1 = (int.from_bytes(word, 'big', signed=True) for word in words[:2])
            require(delta0 * delta1 <= 0, 'V3_SWAP_WITNESS_AMOUNTS')
            amounts = (max(delta0, 0), max(delta1, 0), max(-delta0, 0), max(-delta1, 0))
            concentrated[height, index] = dict(
                sqrt_price_x96=str(int.from_bytes(words[2], 'big')),
                liquidity=str(int.from_bytes(words[3], 'big')),
                tick=int.from_bytes(words[4], 'big', signed=True),
            )
        else:
            amounts = (int.from_bytes(word, 'big') for word in words)
        expected[height].append(dict(
            event_id=f"{block['chain_key']}/{block['hash']}/{tx}/{index}", tx_hash=log['transactionHash'],
            tx_index=tx, log_index=index, pool_id=probe['pool'], token0=probe['token0'], token1=probe['token1'],
            **dict(zip(('amount0_in', 'amount1_in', 'amount0_out', 'amount1_out'), map(str, amounts)))))

    verified = []
    for record in records[1:]:
        block = record['reference']['block']
        height = block['number_or_slot']
        swaps = sorted(expected[height], key=lambda event: event['log_index'])
        batch = record.get('normalized_facts') or {}
        version = batch.get('decoder_version', '')
        if '+cl-swap-state/1' in version and topic in (UNISWAP_V3_SWAP_TOPIC, PANCAKE_V3_SWAP_TOPIC):
            swaps = [dict(swap, concentrated=concentrated[height, swap['log_index']]) for swap in swaps]
        fact_blocks = batch.get('blocks', [])
        require(batch.get('schema_version') == 1 and fact_decoder_base(version) == decoder_version
                and not batch.get('reverted_blocks') and len(fact_blocks) == 1
                and fact_blocks[0]['block'] == block and fact_blocks[0]['swaps'] == swaps,
                'V2_SWAP_WITNESS_FACTS')
        verified.extend(swaps)
    report = swap_witness_report(endpoint, verified)
    report['observations_sha256'] = sha(canonical(observations).encode())
    return report


def swap_witness_report(endpoint, swaps):
    require(swaps, 'V2_SWAP_WITNESS_EMPTY')
    return dict(rpc=endpoint, count=len(swaps), first_swap=swaps[0],
                swaps_sha256=sha(canonical(swaps).encode()))


def capture_finalized_ancestry(directory, config, chain, last, successor):
    archive = Path(config['state']['path']) / 'raw-evidence' / chain['key'].replace(':', '-')
    heads = FinalizedObservations(archive, chain, config['journal']['raw_evidence'])
    heads.scan()
    # The owner may have sealed another observation during shutdown.
    if heads.find(last) is not None:
        return None
    target = last['reference']['block']
    terminal = successor['block']
    height = terminal['number_or_slot']
    numbered = chain['key'] in L2_FINALIZED_ANCESTRY_CHAINS
    limit = MAX_L2_FINALIZED_ANCESTRY_HEADERS if numbered else MAX_FINALIZED_ANCESTRY_HEADERS
    require(0 < height - target['number_or_slot'] < limit,
            'PUBLIC_WINDOW_FINALIZED_ANCESTRY_RANGE')
    urls = sorted(chain['rpc_urls'], key=lambda url: provider_id(url) != successor['provider_id'])
    deadline = time.monotonic() + FINALIZED_ANCESTRY_TIMEOUT

    def fetch_header(number, expected=None):
        method = 'eth_getBlockByNumber' if expected is None else 'eth_getBlockByHash'
        selector = hex(number) if expected is None else expected
        for url in urls:
            require(time.monotonic() < deadline, 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_TIMEOUT')
            try:
                header = window_rpc(url, method, [selector, False])
            except (ValueError, subprocess.TimeoutExpired):
                continue
            if not isinstance(header, dict):
                continue
            if (header.get('number') == hex(number)
                    and (expected is None or header.get('hash') == expected)
                    and all(isinstance(header.get(field), str)
                            and re.fullmatch(r'0x[0-9a-f]{64}', header[field])
                            for field in ('hash', 'parentHash'))):
                return header
        raise ValueError(f'PUBLIC_WINDOW_FINALIZED_ANCESTRY_HEADER height={number}')

    def numbered_headers():
        with ThreadPoolExecutor(max_workers=8) as workers:
            for start in range(target['number_or_slot'], height + 1, 32):
                yield from workers.map(fetch_header, range(start, min(start + 32, height + 1)))

    def linked_headers():
        expected = terminal['hash']
        for number in range(height, target['number_or_slot'] - 1, -1):
            header = fetch_header(number, expected)
            yield header
            expected = header['parentHash']

    lines = []
    size = 0
    previous = None
    for header in (numbered_headers() if numbered else linked_headers()):
        if header['number'] == hex(target['number_or_slot']):
            require(header['hash'] == target['hash'] and header['parentHash'] == target['parent_hash'],
                    'PUBLIC_WINDOW_FINALIZED_ANCESTRY_ENDPOINT')
        if header['number'] == hex(height):
            require(header['hash'] == terminal['hash'], 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_ENDPOINT')
        if numbered and previous is not None:
            require(header['parentHash'] == previous, 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_LINK')
        previous = header['hash']
        line = canonical(header).encode() + b'\n'
        size += len(line)
        require(size <= MAX_FINALIZED_ANCESTRY_BYTES, 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_BUDGET')
        lines.append(line)
    path = directory / 'finalized-ancestry.ndjson'
    with path.open('xb') as output:
        output.writelines(lines if numbered else reversed(lines))
    return path, successor['record_sha256']


def replay(binary, directory, config, chain, first, last, records, *, ancestry=None, parlia=None):
    archive = Path(config['state']['path']) / 'raw-evidence' / chain['key'].replace(':', '-')
    heads = FinalizedObservations(archive, chain, config['journal']['raw_evidence'])
    heads.scan()
    begin, end = heads.find(first), heads.find(last)
    ancestry_report = None
    if ancestry is not None:
        path, head_digest = ancestry
        height = last['reference']['block']['number_or_slot']
        terminal = next((row for settled, candidates in heads.finalized.items() if settled >= height
                         for row in candidates if row['record_sha256'] == head_digest), None)
        require(terminal is not None and end is None, 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_WITNESS')
        bounds = dict(first=last['reference']['block'], last=terminal['block'])
        output = subprocess.run([str(binary), '--verify-finalized-ancestry', str(path)],
                                input=json.dumps(bounds), capture_output=True, text=True, timeout=90)
        if output.returncode:
            raise ValueError(f'PUBLIC_WINDOW_FINALIZED_ANCESTRY {output.stderr[:240]}')
        ancestry_report = json.loads(output.stdout, object_pairs_hook=pairs)
        require(all(ancestry_report[key] == value for key, value in bounds.items())
                and ancestry_report['headers'] == bounds['last']['number_or_slot'] - bounds['first']['number_or_slot'] + 1
                and re.fullmatch('[0-9a-f]{64}', ancestry_report['sha256']), 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_RESULT')
        end = [terminal]
    require(begin and end and capture_time_key(begin[0]['captured_at']) < capture_time_key(end[0]['captured_at']),
            'PUBLIC_WINDOW_FINALIZED_ORDER')
    v2_protocol = {'evm:56': 'pancake-v2'}.get(chain['key'])
    if chain['key'] == 'evm:1' and chain.get('uniswap_v2_complete_journal'):
        v2_protocol = 'uniswap-v2-complete'
    staged_swaps = any(pool['protocol'] == v2_protocol for pool in chain['pools'])
    staged_swaps = staged_swaps or (chain.get('pancake_v3_journal') and any(
        pool['protocol'] in ('pancake-v3', 'pancake-v3-lm-context', 'pancake-v3-bsc-lm-v4') for pool in chain['pools']))
    staged_swaps = staged_swaps or (chain.get('uniswap_v3_journal') and any(
        pool['protocol'] == 'uniswap-v3' for pool in chain['pools']))
    staged_swaps = staged_swaps or (chain.get('op_stack_swap_journal') and any(
        OP_STACK_V2_PROBE_CHAINS.get(pool['protocol']) == chain['key'] for pool in chain['pools']))
    staged_provider = STAGED_SETTLEMENT if chain['key'] == 'evm:43114' else STAGED_V2 if staged_swaps else STAGED_V1
    sources, staged = read_window(archive, chain['rpc_urls'], chain['key'], rpc_type=NumberedArchiveRPC,
                                  staged_provider=staged_provider)
    if chain['key'] in ('evm:56', 'evm:43114') or chain.get('uniswap_v3_journal') or chain.get('op_stack_swap_journal'):
        primary, secondary = sources.values()
        primary.state_peer, secondary.state_peer = secondary, primary
    loopback = copy.deepcopy(config)
    loopback['state']['path'] = str(directory / 'reconstruction')
    start = first['reference']['block']['number_or_slot']
    finish = last['reference']['block']['number_or_slot']
    with ExitStack() as servers:
        local = []
        for url in chain['rpc_urls']:
            source = sources[provider_id(url)]
            servers.callback(source.close)
            local.append(source.start())
        loopback['chains'][0]['rpc_urls'] = local
        path = directory / 'offline-config.yaml'
        path.touch(mode=0o600, exist_ok=False)
        path.write_text(json.dumps(loopback))
        command = [str(binary), '--config', str(path), '--provider-finalized',
                   '--first', str(start), '--last', str(finish)]
        if parlia is not None:
            headers, anchor = parlia
            command.extend(['--parlia-headers', str(headers), '--parlia-anchor', anchor])
        result = subprocess.run(command, capture_output=True, timeout=625)
        misses = [entry for source in sources.values() for entry in source.trace]
        if result.returncode:
            raise RuntimeError(f"public EVM replay failed {result.stderr.decode(errors='replace')[:400]} {misses[:3]}")
        require(not misses and all(source.served for source in sources.values()), 'PUBLIC_WINDOW_REPLAY_COVERAGE')
        decoded = json.loads(result.stdout, object_pairs_hook=pairs)
    rows = verify_replay(decoded, first, last, records, staged)
    observed_window = dict(initial_snapshot=first, records=records, final_snapshot=last)
    report = dict(chain_key=chain['key'], scope='public-provider-finalized-journal',
                  first=first['reference'], last=last['reference'], commits=rows,
                  window_sha256=sha(canonical(observed_window).encode()), finalized=dict(first=begin, last=end),
                  archive=dict(records=len(heads.files), bytes=heads.bytes),
                  providers=[dict(rpc=url, provider_id=source.source, requests=source.served,
                                  replayed_batches=source.served_batches,
                                  rerouted_state_requests=source.rerouted_state_requests)
                             for url, source in zip(chain['rpc_urls'], sources.values())])
    if ancestry_report is not None:
        report['finalized']['last_ancestry'] = ancestry_report
    if parlia is not None:
        signed = decoded.get('parlia')
        require(signed and signed['anchor']['hash'] == anchor.lower() and signed['anchor']['height'] <= start
                and signed['finalized']['height'] >= finish, 'PUBLIC_WINDOW_PARLIA_COVERAGE')
        report['finalized']['parlia'] = signed
    if history := decoded.get('history'):
        require(any(row['block'] == history['block'] and row['swap_count'] == history['swap_count'] > 0 for row in rows)
                and all(re.fullmatch(r'[0-9a-f]{64}', history[key])
                        for key in ('scope_dataset_id', 'dataset_id', 'evidence_sha256')), 'PUBLIC_WINDOW_HISTORY_EVIDENCE')
        report['history'] = history
    return report


def replay_report(binary, directory, config, chain, online, *, ancestry=None, parlia=None):
    if 'swap_witness_observations' in online:
        pool, = chain['pools']
        probe = dict(pool=pool['id'], protocol=pool['protocol'], token0=pool['token0'], token1=pool['token1'])
        target = dict(chain_key=chain['key'], public_pool_probe=probe)
        witness = verify_swap_witness(target, online['records'], online['swap_witness_observations'])
        require(online.get('swap_witness') == witness, 'PUBLIC_WINDOW_RETAINED_SWAP_WITNESS')
    elif 'swap_witness' in online:
        # Older windows retained a summary and native owner evidence only.
        pool, = chain['pools']
        scope = SWAP_WITNESSES.get((chain['key'], pool['protocol']))
        require(scope is not None, 'V2_SWAP_WITNESS_SCOPE')
        require(pool['protocol'] not in OP_STACK_V2_PROBE_CHAINS, 'PUBLIC_WINDOW_SWAP_WITNESS_REQUIRED')
        swaps = [
            swap
            for record in online['records'][1:]
            for block in (record.get('normalized_facts') or {}).get('blocks', [])
            for swap in block['swaps']
        ]
        require(online['swap_witness'] == swap_witness_report(scope[0], swaps),
                'PUBLIC_WINDOW_RETAINED_SWAP_WITNESS')
    args = (binary, directory, config, chain, online['first'], online['last'], online['records'])
    result = replay(*args, ancestry=ancestry, parlia=parlia)
    result['pool_checks'] = online['pool_checks']
    result['max_baseline_age_ms'] = config['startup']['max_baseline_age_ms']
    result['max_tail_blocks'] = config['startup']['max_tail_blocks']
    result['block_stage_workers'] = chain.get('block_stage_workers', 2)
    result['poll_interval_ms'] = config['journal']['poll_interval_ms']
    result['raw_evidence_max_bytes'] = config['journal']['raw_evidence']['max_bytes']
    if 'swap_witness' in online:
        require(result.get('history'), 'PUBLIC_WINDOW_HISTORY_EVIDENCE_REQUIRED')
        result['swap_witness'] = online['swap_witness']
    verify_window_quotes(chain, online, result)
    if 'quote_windows' in online:
        windows = online['quote_windows']
        require(isinstance(windows, list) and 2 <= len(windows) <= min(4, len(online['records'])),
                'PUBLIC_WINDOW_CONSECUTIVE_QUOTE_COUNT')
        require(all(windows[-1].get(key) == online.get(key)
                    for key in ('quotes', 'quoter_observations', 'quoter_rpc_urls', 'quoter_hash_pinned')),
                'PUBLIC_WINDOW_TERMINAL_QUOTE_EVIDENCE')
        checks = []
        for record, window in zip(online['records'][-len(windows):], windows):
            require(window['snapshot_ref'] == record['reference'], 'PUBLIC_WINDOW_QUOTE_SNAPSHOT')
            evidence = {}
            verify_window_quotes(chain, dict(window, records=[record]), evidence)
            require(len(evidence.get('quote_checks', [])) == 4, 'PUBLIC_WINDOW_QUOTE_COVERAGE')
            checks.append(dict(evidence, snapshot_ref=window['snapshot_ref']))
        result['consecutive_quote_checks'] = checks
    return result


def verify_window_quotes(chain, online, result):
    if 'quotes' in online:
        pool, = chain['pools']
        probe = dict(pool, pool=pool['id'])
        is_v3 = pool['protocol'] in V3_PROBE_PROTOCOLS
        if is_v3:
            probe['factory'] = pool['v3']['expected_factory']
        target = dict(chain_key=chain['key'], public_pool_probe=probe)
        require(is_v3 and chain['key'] in V3_QUOTERS or (chain['key'], pool['protocol']) in SWAP_WITNESSES,
                'PUBLIC_WINDOW_QUOTE_SCOPE')
        quotes = online['quotes']
        require(isinstance(quotes, list), 'PUBLIC_WINDOW_QUOTE_COVERAGE')
        # BSC captures made before the ExactOut adapter covered ExactIn only.
        exact_out = pool['protocol'] != 'pancake-v2' or len(quotes) != 2
        last_record = online['records'][-1]
        quoter_amounts = None
        if is_v3:
            block = last_record['reference']['block']
            observations = online['quoter_observations']
            pin_hash = online.get('quoter_hash_pinned', False)
            require(type(pin_hash) is bool and (not pin_hash or 'quoter_rpc_urls' in online),
                    'PUBLIC_WINDOW_QUOTER_ANCHOR')
            if pool['protocol'] == 'pancake-v3' or 'quoter_rpc_urls' in online:
                sources = online.get('quoter_rpc_urls', chain['rpc_urls'])
                require(valid_quoter_sources(sources) and isinstance(observations, dict)
                        and set(observations) == set(sources), 'PUBLIC_WINDOW_QUOTER_SOURCES')
                first_amounts, second_amounts = (replay_v3_quoter(
                    target, block, observations[url], bind_pool=True, pin_hash=pin_hash)
                                                for url in sources)
                require(first_amounts == second_amounts, 'PUBLIC_WINDOW_QUOTER_DISAGREEMENT')
                quoter_amounts = first_amounts
                result['quoter_rpc_urls'] = sources
                if pin_hash:
                    result['quoter_hash_pinned'] = True
            else:
                quoter_amounts = replay_v3_quoter(target, block, observations)
        elif pool['protocol'] in OP_STACK_V2_PROBE_CHAINS:
            block = last_record['reference']['block']
            sources = online['quoter_rpc_urls']
            observations = online['quoter_observations']
            require(valid_quoter_sources(sources) and isinstance(observations, dict)
                    and set(observations) == set(sources), 'PUBLIC_WINDOW_QUOTER_SOURCES')
            first_amounts, second_amounts = (
                replay_quote_observations(observations[url], 6, lambda read: op_stack_v2_quote_amounts(
                    target, block, quotes, read)) for url in sources)
            require(first_amounts == second_amounts, 'PUBLIC_WINDOW_QUOTER_DISAGREEMENT')
            quoter_amounts = first_amounts
            result['quoter_rpc_urls'] = sources
        verify_quotes(target, last_record, quotes, exact_out=exact_out, quoter_amounts=quoter_amounts)
        result['quote_checks'] = [
            dict(kind=quote['kind'], gross_buy_amount=quote['grossBuyAmount'],
                 sell_amount=quote.get('requiredSellAmount', quote.get('consumedIn')),
                 quote_sha256=sha(canonical(quote).encode()),
                 sell_token=request['sellToken'], buy_token=request['buyToken'])
            for request, quote in zip(quote_requests(target, exact_out=exact_out), quotes)
        ]


def verified_quote_report(chain, online, result):
    require('quotes' in online and 'quote_checks' in result, 'PUBLIC_WINDOW_QUOTE_COVERAGE')
    verified = {
        'snapshot_ref': online['records'][-1]['reference'],
        'pool_id': chain['pools'][0]['id'],
        'quotes': online['quotes'],
    }
    if 'replayed_router' in result:
        verified['replayed_router'] = result['replayed_router']
    if 'quote_windows' in online:
        verified['consecutive_windows'] = [
            dict(snapshot_ref=batch['snapshot_ref'], quotes=batch['quotes'],
                 quote_checks=check['quote_checks'],
                 quoter_source_count=len(check.get('quoter_rpc_urls', [])),
                 quoter_hash_pinned=check.get('quoter_hash_pinned', False))
            for batch, check in zip(online['quote_windows'], result['consecutive_quote_checks'], strict=True)
        ]
    return verified


def replay_retained(binary, directory, target, minimum, require_swaps, *, parlia=None, quote_binary=None,
                    include_quote_report=False):
    config_path = directory / 'config-dev.yaml'
    require(config_path.stat().st_size <= 1 << 20, 'PUBLIC_WINDOW_CONFIG_FILE_BUDGET')
    config = json.loads(config_path.read_bytes(), object_pairs_hook=pairs)
    chain, = config['chains']
    probe = target['public_pool_probe']
    protocol = probe['protocol']
    identity_fields = ('protocol', 'token0', 'token1')
    pool, = chain['pools']
    op_stack = protocol in OP_STACK_V2_PROBE_CHAINS
    relayed = op_stack and len(chain['rpc_urls']) == 2 and all(loopback_rpc(url) for url in chain['rpc_urls'])
    require(chain['key'] == target['chain_key'] and len(set(chain['rpc_urls'])) == 2
            and (relayed or all(url.startswith('https://') for url in chain['rpc_urls']))
            and not chain.get('proof_rpc_url'), 'PUBLIC_WINDOW_RETAINED_SCOPE')
    profile = pool['v3' if protocol in V3_PROBE_PROTOCOLS else 'stable' if op_stack else 'v2']
    require(chain['genesis_hash'] == target['genesis_hash'] and pool['id'] == probe['pool']
            and all(pool[key] == probe[key] for key in (*identity_fields, 'fee_numerator', 'fee_denominator'))
            and profile['expected_factory'] == probe['factory']
            and profile['expected_code_sha256'] == probe['runtime_sha256'], 'PUBLIC_WINDOW_RETAINED_POOL_SCOPE')
    if protocol == 'pancake-v3':
        require(profile.get('expected_factory_code_sha256') == probe['factory_runtime_sha256'],
                'PUBLIC_WINDOW_RETAINED_POOL_SCOPE')
    if chain.get('uniswap_v3_state_proof'):
        factory_code = probe.get('factory_runtime_sha256', '')
        require(protocol == 'uniswap-v3' and re.fullmatch('[0-9a-f]{64}', factory_code)
                and profile.get('expected_factory_code_sha256') == factory_code,
                'PUBLIC_WINDOW_UNISWAP_V3_STATE_PROOF_SCOPE')
    if chain.get('pancake_v2_state_proof'):
        require(chain['key'] == 'evm:56' and protocol == 'pancake-v2',
                'PUBLIC_WINDOW_PANCAKE_V2_STATE_PROOF_SCOPE')
    if chain.get('pancake_v3_state_proof'):
        require(chain['key'] == 'evm:56' and protocol == 'pancake-v3',
                'PUBLIC_WINDOW_PANCAKE_V3_STATE_PROOF_SCOPE')
    if chain.get('op_stack_v2_state_proof'):
        require(OP_STACK_V2_PROBE_CHAINS.get(protocol) == chain['key'],
                'PUBLIC_WINDOW_OP_STACK_V2_STATE_PROOF_SCOPE')
    if op_stack:
        require(chain.get('op_stack_swap_journal') is True and profile == op_stack_v2_identity(probe),
                'PUBLIC_WINDOW_RETAINED_POOL_SCOPE')
    config['state']['path'] = str(directory / 'state')
    online_path = directory / 'online-window.json'
    require(online_path.stat().st_size <= 512 << 20, 'PUBLIC_WINDOW_JOURNAL_FILE_BUDGET')
    with online_path.open() as data:
        online = json.load(data, object_pairs_hook=pairs)
    first, last, records = online['first'], online['last'], online['records']
    historical = online.get('historical_relay')
    if relayed:
        height = last['reference']['block']['number_or_slot']
        require(isinstance(historical, dict) and set(historical) == {'rpc_urls', 'observed_finalized'}
                and valid_quoter_sources(historical['rpc_urls'])
                and isinstance(historical['observed_finalized'], list)
                and len(historical['observed_finalized']) == 2
                and all(type(h) is int and h >= height for h in historical['observed_finalized']),
                'PUBLIC_WINDOW_RETAINED_RELAY_SOURCE')
    else:
        require(historical is None, 'PUBLIC_WINDOW_RETAINED_RELAY_SOURCE')
    require(2 <= minimum <= len(records) - 1 <= config['startup']['max_tail_blocks'], 'PUBLIC_WINDOW_TAIL_BOUND')
    verify_journal(first, last, records, minimum)
    first_check, last_check = online['pool_checks']
    for check, snapshot in ((first_check, first), (last_check, last)):
        published, = snapshot['pools']
        require(published['pool_id'] == probe['pool'] and published['chain_key'] == chain['key']
                and all(published[key] == probe[key] for key in identity_fields), 'PUBLIC_WINDOW_RETAINED_POOL_SCOPE')
        if protocol in V3_PROBE_PROTOCOLS:
            state = published['v3']
            fields = ('sqrt_price_x96', 'tick', 'liquidity', 'tick_spacing', 'tick_words', 'ticks')
            if chain.get('uniswap_v3_state_proof'):
                require(state.get('factory_code_sha256') == profile['expected_factory_code_sha256'],
                        'PUBLIC_WINDOW_UNISWAP_V3_STATE_PROOF_SCOPE')
            if protocol == 'pancake-v3':
                require(state['factory_code_sha256'] == probe['factory_runtime_sha256'],
                        'PUBLIC_WINDOW_RETAINED_POOL_SCOPE')
                state = dict(state, fee_protocol=state.get('fee_protocol', 0))
                fields += ('fee_protocol',)
        else:
            state = published
            fields = ('reserve0', 'reserve1')
            if op_stack:
                state = dict(published, rate0=published['stable']['rate0'], rate1=published['stable']['rate1'])
                fields += ('rate0', 'rate1', 'fee_numerator')
        require(check['block'] == snapshot['reference']['block'] and check['block']['chain_key'] == chain['key']
                and check['pool'] == probe['pool'] and check.get('protocol', protocol) == protocol
                and check['contract_state'] == {key: state[key] for key in fields}, 'PUBLIC_WINDOW_RETAINED_WITNESS')
    if protocol == 'pancake-v3' or op_stack or chain.get('pancake_v2_state_proof'):
        require('pool_witness_records' in online, 'PUBLIC_WINDOW_POOL_WITNESS_REQUIRED')
    if 'pool_witness_records' in online:
        first_records, last_records = online['pool_witness_records']
        witness_chain = dict(chain, rpc_urls=historical['rpc_urls']) if relayed else chain
        verify_pool_witness(target, witness_chain, first_check, first_records)
        verify_pool_witness(target, witness_chain, last_check, last_records)
    require(not require_swaps or 'swap_witness' in online, 'PUBLIC_WINDOW_SWAP_WITNESS_REQUIRED')
    ancestry = None
    if 'finalized_ancestry_head' in online:
        digest = online['finalized_ancestry_head']
        require(isinstance(digest, str) and re.fullmatch('[0-9a-f]{64}', digest), 'PUBLIC_WINDOW_FINALIZED_ANCESTRY_WITNESS')
        ancestry = directory / 'finalized-ancestry.ndjson', digest
    with tempfile.TemporaryDirectory(prefix='xone-public-evm-replay-') as workspace:
        result = replay_report(binary, Path(workspace), config, chain, online, ancestry=ancestry, parlia=parlia)
        if relayed:
            result['historical_relay'] = historical
        if quote_binary is not None:
            checks = {
                batch['snapshot_ref']['journal_seq']: batch['quote_checks']
                for batch in result.get('consecutive_quote_checks', [])
            }
            if result.get('quote_checks'):
                checks[online['records'][-1]['reference']['journal_seq']] = result['quote_checks']
            result['replayed_router'] = replay_window_router(quote_binary, target, config, online, checks)
        if include_quote_report:
            result['verified_quote_report'] = verified_quote_report(chain, online, result)
        return result


def main(argv=None):
    targets = json.loads((ROOT / 'integration/config/chain-targets.json').read_bytes())['targets']
    eligible = [name for name, target in targets.items() if target['family'] == 'evm' and 'public_pool_probe' in target]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--chain', choices=eligible, default='bsc')
    parser.add_argument('--pool-protocol', help='select a pinned public pool by protocol on this chain')
    parser.add_argument('--uniswap-v3-state-proof', action='store_true',
                        help='require state-root proofs for the pinned Uniswap V3 pool during capture')
    parser.add_argument('--pancake-v2-state-proof', action='store_true',
                        help='require state-root proofs for the pinned BNB Smart Chain Pancake V2 pool')
    parser.add_argument('--pancake-v3-state-proof', action='store_true',
                        help='require state-root proofs for the pinned BNB Smart Chain Pancake V3 pool')
    parser.add_argument('--op-stack-v2-state-proof', action='store_true',
                        help='derive the pinned Aerodrome or Velodrome V2 pool from state-root proofs')
    parser.add_argument('--commits', type=int, default=3, help='minimum consecutive commits after the baseline')
    parser.add_argument('--require-swaps', action='store_true',
                        help='require public RPC logs matching journal facts for the pinned pool')
    parser.add_argument('--window-timeout', type=int, default=120, help='seconds to observe the owner after startup')
    parser.add_argument('--max-finalized-age-seconds', type=int,
                        help='override the development baseline age limit for this finalized capture and replay')
    parser.add_argument('--max-tail-blocks', type=int,
                        help='override the owner catch-up limit for this capture and replay')
    parser.add_argument('--block-stage-workers', type=int, choices=range(1, 5),
                        help='override the owner staging concurrency for this capture')
    parser.add_argument('--poll-interval-ms', type=int, help='override the owner polling interval for this capture')
    parser.add_argument('--raw-evidence-max-mib', type=int,
                        help='override the capture archive byte budget within the offline replay limit')
    parser.add_argument('--rpc-urls', nargs=2, metavar=('PRIMARY', 'SECONDARY'),
                        help='use two public HTTPS RPC endpoints for this capture')
    parser.add_argument('--avalanche-node', metavar='BASE_URL',
                        help='use a bootstrapped AvalancheGo mainnet node with a PublicNode receipt witness')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--capture-directory', type=Path,
                      help='retain the online journal and raw evidence in a new private directory')
    mode.add_argument('--replay-directory', type=Path,
                      help='replay a retained online window without contacting upstream RPC')
    parser.add_argument('--replay-quote-report', type=Path,
                        help='write a quote coverage report after verifying a retained window')
    parser.add_argument('--go-binary', type=Path, default=ROOT / 'chain-parser-go/bin/chain-parser-go')
    parser.add_argument('--replay-binary', type=Path, default=ROOT / 'chain-parser-go/bin/replay-beacon-window')
    parser.add_argument('--quote-binary', type=Path,
                        help='check address-free quotes through Router in a live or retained window')
    parser.add_argument('--quoter-rpc-urls', nargs=2, metavar=('FIRST', 'SECOND'),
                        help='use two HTTPS sources for the selected pool\'s original contract quotes')
    parser.add_argument('--require-dual-quoter', action='store_true',
                        help='check contract quotes pinned to the block hash on both configured RPC sources')
    parser.add_argument('--quote-blocks', type=int, choices=range(1, 5), default=1,
                        help='number of consecutive blocks with full Router quotes')
    parser.add_argument('--parlia-headers', type=Path, help='verify retained BSC replay blocks against this signed NDJSON window')
    parser.add_argument('--parlia-anchor', help='independently pinned epoch hash for --parlia-headers')
    args = parser.parse_args(argv)
    if args.replay_quote_report is not None and args.replay_directory is None:
        parser.error('--replay-quote-report requires --replay-directory')
    if args.avalanche_node is not None and (args.chain != 'avalanche' or args.rpc_urls is not None
                                           or args.replay_directory is not None):
        parser.error('--avalanche-node requires a live Avalanche capture')
    target = targets[args.chain]
    default_probe = target['public_pool_probe']
    if args.pool_protocol is not None and args.pool_protocol != default_probe['protocol']:
        alternative = target.get('additional_public_pool_probes', {}).get(args.pool_protocol)
        if alternative is None:
            parser.error(f'no pinned {args.pool_protocol} public pool on {args.chain}')
        target = dict(target, public_pool_probe=alternative)
    quote_scope = target['chain_key'], target['public_pool_probe']['protocol']
    op_stack = OP_STACK_V2_PROBE_CHAINS.get(quote_scope[1]) == quote_scope[0]
    if args.quote_blocks > 1 and args.quote_binary is None and args.replay_directory is None:
        parser.error('--quote-blocks requires a live quote capture')
    if args.quote_binary is not None and (quote_scope not in SWAP_WITNESSES and
            not (quote_scope[1] in V3_PROBE_PROTOCOLS and quote_scope[0] in V3_QUOTERS)):
        parser.error('--quote-binary requires a supported quote window')
    contract_quotes = quote_scope[1] in V3_PROBE_PROTOCOLS and quote_scope[0] in V3_QUOTERS or op_stack
    if args.require_dual_quoter and (not contract_quotes or
                                     args.quote_binary is None and args.replay_directory is None):
        parser.error('--require-dual-quoter requires a live or retained contract quote capture')
    if args.quoter_rpc_urls is not None and (not contract_quotes or args.quote_binary is None
                                             or args.replay_directory is not None
                                             or not valid_quoter_sources(args.quoter_rpc_urls)):
        parser.error('--quoter-rpc-urls requires a live contract quote capture and two distinct HTTPS hosts')
    parlia = None
    if args.parlia_headers is not None or args.parlia_anchor is not None:
        if (args.chain != 'bsc' or args.replay_directory is None or args.parlia_headers is None
                or not re.fullmatch(r'0x[0-9a-fA-F]{64}', args.parlia_anchor or '')):
            parser.error('--parlia-headers and --parlia-anchor require a retained BSC replay and a 32-byte epoch hash')
        parlia = args.parlia_headers.resolve(), args.parlia_anchor
    if args.require_swaps:
        if (target['chain_key'], target['public_pool_probe']['protocol']) not in SWAP_WITNESSES:
            parser.error('--require-swaps requires a supported pinned pool')
        if args.commits > MAX_SWAP_WINDOW_BLOCKS:
            parser.error(f'--require-swaps supports at most {MAX_SWAP_WINDOW_BLOCKS} commits')
    try:
        if args.replay_directory is not None:
            proof_overrides = (args.uniswap_v3_state_proof, args.pancake_v2_state_proof,
                               args.pancake_v3_state_proof, args.op_stack_v2_state_proof)
            capture_overrides = (args.max_finalized_age_seconds, args.max_tail_blocks,
                                 args.block_stage_workers, args.poll_interval_ms,
                                 args.raw_evidence_max_mib, args.rpc_urls)
            if any(proof_overrides) or any(value is not None for value in capture_overrides):
                parser.error('--replay-directory uses the retained capture configuration')
            quote_binary = args.quote_binary.resolve() if args.quote_binary is not None else None
            result = replay_retained(args.replay_binary.resolve(), args.replay_directory.resolve(),
                                     target, args.commits, args.require_swaps, parlia=parlia, quote_binary=quote_binary,
                                     include_quote_report=args.replay_quote_report is not None)
            batches = result.get('consecutive_quote_checks', [])
            if args.quote_blocks > 1:
                require(len(batches) >= args.quote_blocks, 'PUBLIC_WINDOW_CONSECUTIVE_QUOTE_COUNT')
            if args.require_dual_quoter:
                require(all(valid_quoter_sources(batch.get('quoter_rpc_urls', []))
                            for batch in batches or [result]), 'PUBLIC_WINDOW_QUOTER_SOURCES')
                if quote_scope[1] in V3_PROBE_PROTOCOLS:
                    require(all(batch.get('quoter_hash_pinned') is True for batch in batches or [result]),
                            'PUBLIC_WINDOW_QUOTER_ANCHOR')
            if args.replay_quote_report is not None:
                with args.replay_quote_report.open('x', encoding='utf-8') as output:
                    json.dump(result.pop('verified_quote_report'), output)
            print(json.dumps(result), flush=True)
            return 0
        node_rpc_url = avalanche_node_rpc(args.avalanche_node) if args.avalanche_node is not None else None
        config, chain = config_for(target, args.rpc_urls, node_rpc_url=node_rpc_url,
                                  uniswap_v3_state_proof=args.uniswap_v3_state_proof,
                                  pancake_v2_state_proof=args.pancake_v2_state_proof,
                                  pancake_v3_state_proof=args.pancake_v3_state_proof,
                                  op_stack_v2_state_proof=args.op_stack_v2_state_proof)
        if args.max_finalized_age_seconds is not None:
            if not 1 <= args.max_finalized_age_seconds <= 315360000:
                parser.error('--max-finalized-age-seconds must be between 1 and 315360000')
            config['startup']['max_baseline_age_ms'] = args.max_finalized_age_seconds * 1000
        if args.max_tail_blocks is not None:
            if not 2 <= args.max_tail_blocks <= 100000:
                parser.error('--max-tail-blocks must be between 2 and 100000')
            config['startup']['max_tail_blocks'] = args.max_tail_blocks
        if args.block_stage_workers is not None:
            chain['block_stage_workers'] = args.block_stage_workers
        if args.poll_interval_ms is not None:
            if not 1 <= args.poll_interval_ms <= 60000:
                parser.error('--poll-interval-ms must be between 1 and 60000')
            config['journal']['poll_interval_ms'] = args.poll_interval_ms
        if args.raw_evidence_max_mib is not None:
            raw = config['journal']['raw_evidence']
            maximum = REPLAY_LIMITS['max_bytes'] >> 20
            minimum = (raw['max_record_bytes'] + (1 << 20) - 1) >> 20
            if not minimum <= args.raw_evidence_max_mib <= maximum:
                parser.error(f'--raw-evidence-max-mib must be between {minimum} and {maximum}')
            raw['max_bytes'] = args.raw_evidence_max_mib << 20
        if not (2 <= args.commits <= config['startup']['max_tail_blocks']
                and 1 <= args.window_timeout <= MAX_WINDOW_SECONDS):
            parser.error(f'--commits must fit a multi-block tail and --window-timeout must be 1 to {MAX_WINDOW_SECONDS} seconds')
        retained = args.capture_directory
        if retained is not None:
            retained = retained.resolve()
            retained.mkdir(mode=0o700)
        workspace = nullcontext(retained) if retained else tempfile.TemporaryDirectory(prefix='xone-public-evm-window-')
        with workspace as tmp:
            directory = Path(tmp)
            capture_options = {} if args.quote_binary is None else {'quote_binary': args.quote_binary.resolve()}
            if args.quote_blocks > 1:
                capture_options['quote_blocks'] = args.quote_blocks
            first, last, records, first_check, successor, quotes = capture(
                args.go_binary.resolve(), config, target, directory, args.commits, args.window_timeout,
                args.require_swaps, **capture_options)
            witness = state_witness(chain)
            last_check = check_window_pool(target, witness, last, config['startup']['max_baseline_age_ms'])
            online = dict(first=first, last=last, records=records, pool_checks=[first_check, last_check])
            if quotes is not None:
                protocol = chain['pools'][0]['protocol']
                sources = None
                if (protocol == 'pancake-v3' or protocol in OP_STACK_V2_PROBE_CHAINS
                        or args.quoter_rpc_urls is not None or args.require_dual_quoter):
                    sources = args.quoter_rpc_urls or chain['rpc_urls']
                batches = [quotes] if args.quote_blocks == 1 else quotes
                evidence = [capture_window_quote_batch(
                    target, record['reference'], batch, last_check['rpc'], sources,
                    pin_hash=args.require_dual_quoter)
                    for record, batch in zip(records[-len(batches):], batches)]
                online.update({key: value for key, value in evidence[-1].items() if key != 'snapshot_ref'})
                if args.quote_blocks > 1:
                    online['quote_windows'] = evidence
            if 'rpc_records' in first_check or 'rpc_records' in last_check:
                first_records, last_records = first_check.pop('rpc_records'), last_check.pop('rpc_records')
                verify_pool_witness(target, chain, first_check, first_records)
                verify_pool_witness(target, chain, last_check, last_records)
                online['pool_witness_records'] = [first_records, last_records]
            if args.require_swaps:
                online['swap_witness'], online['swap_witness_observations'] = witness_swaps(
                    target, records, owner_urls=chain['rpc_urls'])
            ancestry = None
            try:
                if successor is not None:
                    ancestry = capture_finalized_ancestry(directory, config, chain, last, successor)
                    if ancestry is not None:
                        online['finalized_ancestry_head'] = ancestry[1]
            finally:
                if retained is not None:
                    with (directory / 'online-window.json').open('x') as output:
                        json.dump(online, output)
            result = replay_report(args.replay_binary.resolve(), directory, config, chain, online, ancestry=ancestry)
            if retained is not None and 'quotes' in online:
                with (directory / 'verified-quotes.json').open('x', encoding='utf-8') as output:
                    json.dump(verified_quote_report(chain, online, result), output)
            print(json.dumps(result), flush=True)
    except (KeyError, TypeError, OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
        print(f'{args.chain} public EVM window FAILED {error}', file=sys.stderr, flush=True)
        return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())
