"""Capture a separate, recent BSC finalized window for the normal Pancake V2 owner."""
from concurrent.futures import ThreadPoolExecutor
import gzip
import json
from pathlib import Path
import re
import threading

from current_v2_evidence import canonical, require
from public_rpc_smoke import rpc
from r02_public_factory_process import (
    CASES, capture_rpc_reply, factory_archive_digest, proxy, rpc_request_key,
)
from slipstream_history_window import READ_ONLY_METHODS, read_rpc_cache


CASE = CASES['bsc-single-source']
SOURCES = ('https://docs-demo.bsc.quiknode.pro', 'https://bsc-dataseed.bnbchain.org')
HEADER = 'eth_getBlockByNumber'
FINAL = rpc_request_key(HEADER, ['finalized', False])
MAX_BYTES = 128 << 20


def _ref(header):
    require(isinstance(header, dict) and all(re.fullmatch('0x[0-9a-f]{64}', header[k])
            for k in ('hash', 'parentHash', 'stateRoot')), 'BSC_RECENT_HEADER')
    return dict(chain_key=CASE.chain, number_or_slot=int(header['number'], 16),
                hash=header['hash'], parent_hash=header['parentHash'], timestamp_ms=int(header['timestamp'], 16) * 1000)


def _capture():
    def head(endpoint):
        return {FINAL: rpc(endpoint, HEADER, ['finalized', False], exchange=capture_rpc_reply)}

    with ThreadPoolExecutor(max_workers=2) as workers:
        rows = dict(zip(SOURCES, workers.map(head, SOURCES), strict=True))
        height = min(_ref(source[FINAL])['number_or_slot'] for source in rows.values())

        def pin(endpoint):
            for method, params in (('eth_chainId', []), (HEADER, ['0x0', False]), (HEADER, [hex(height), False])):
                rows[endpoint][rpc_request_key(method, params)] = rpc(endpoint, method, params,
                                                                      exchange=capture_rpc_reply)

        list(workers.map(pin, SOURCES))
    return rows


def _anchor(rows):
    require(rows.keys() == set(SOURCES), 'BSC_RECENT_SOURCES')
    height = min(_ref(source[FINAL])['number_or_slot'] for source in rows.values())
    require(height > 136159243, 'BSC_RECENT_HEIGHT')
    headers = []
    for source in rows.values():
        require(source[rpc_request_key('eth_chainId', [])] == '0x38'
                and source[rpc_request_key(HEADER, ['0x0', False])]['hash'] == CASE.genesis, 'BSC_RECENT_CHAIN')
        header = source[rpc_request_key(HEADER, [hex(height), False])]
        ref = _ref(header)
        require(ref['number_or_slot'] == height and (int(source[FINAL]['number'], 16) != height or
                (_ref(source[FINAL]) == ref and source[FINAL]['stateRoot'] == header['stateRoot'])),
                'BSC_RECENT_FINALIZED')
        headers.append((ref, header['stateRoot']))
    require(headers[0] == headers[1], 'BSC_RECENT_DISAGREEMENT')
    return headers[0][0]


class RecentRPC:
    """Keep the original finalized heads alongside the exact per-source RPC result maps."""

    def __init__(self, path, digest=None):
        self.path = Path(path)
        self.digest = digest
        self.missed = threading.Event()
        if digest is None:
            require(not self.path.exists() and not self.path.is_symlink(), 'BSC_RECENT_EXISTS')
            self.rows = _capture()
        else:
            require(not self.path.is_symlink() and factory_archive_digest(self.path) == digest, 'BSC_RECENT_DIGEST')
            self.rows = read_rpc_cache(self.path, MAX_BYTES)
            require(factory_archive_digest(self.path) == digest, 'BSC_RECENT_DIGEST')
        self.block = _anchor(self.rows)

    def serve(self, stack):
        urls = [proxy(stack, endpoint, lambda: self.block['number_or_slot'], self.rows[endpoint],
                      retain_all=self.digest is None, offline=self.digest is not None, offline_miss=self.missed,
                      allowed_methods=READ_ONLY_METHODS) for endpoint in SOURCES]
        return [urls[0], urls[1].replace('127.0.0.1', 'localhost')]

    def finish(self):
        require(not self.missed.is_set() and _anchor(self.rows) == self.block, 'BSC_RECENT_INCOMPLETE')
        pool = CASE.static_pool
        expected = {CASE.factory['address'], pool['id'], pool['token0'], pool['token1']}
        proven = set()
        for source in self.rows.values():
            for key, result in source.items():
                if key == 'rpc_errors':
                    continue
                method, params = json.loads(key)
                require(method in READ_ONLY_METHODS and key == rpc_request_key(method, params), 'BSC_RECENT_REQUEST')
                if method == 'eth_getProof' and result is not None:
                    address, _, anchor = params
                    require(anchor in (dict(blockHash=self.block['hash'], requireCanonical=True),
                                       hex(self.block['number_or_slot'])) and result['address'] == address,
                            'BSC_RECENT_PROOF_ANCHOR')
                    proven.add(address)
        # The owner verifies account and storage paths against this block's state root.
        require(expected <= proven, 'BSC_RECENT_PROOF_COVERAGE')
        if self.digest is not None:
            require(factory_archive_digest(self.path) == self.digest, 'BSC_RECENT_DIGEST')
            return self.digest
        payload = canonical(self.rows).encode()
        require(len(payload) <= MAX_BYTES, 'BSC_RECENT_SIZE')
        with gzip.open(self.path, 'xb') as stream:
            stream.write(payload)
        return factory_archive_digest(self.path)
