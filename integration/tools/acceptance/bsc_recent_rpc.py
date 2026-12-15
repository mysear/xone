"""Capture a separate, recent BSC finalized window for the normal Pancake V2 owner."""
from concurrent.futures import ThreadPoolExecutor
import gzip
import json
from pathlib import Path
import re
import threading

from current_v2_evidence import canonical, require
from public_evm_window import V2_SWAP_TOPIC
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


def _window_heights(rows, head, *, capture=False):
    params = [dict(address=CASE.static_pool['id'], fromBlock=hex(head - 80), toBlock=hex(head - 1))]
    key = rpc_request_key('eth_getLogs', params)
    primary = rows[SOURCES[0]]
    if capture:
        primary[key] = rpc(SOURCES[0], 'eth_getLogs', params, exchange=capture_rpc_reply)
    logs = primary.get(key)
    require(isinstance(logs, list) and all(log['address'] == CASE.static_pool['id']
            and head - 80 <= int(log['blockNumber'], 16) < head and not log.get('removed')
            for log in logs), 'BSC_RECENT_DISCOVERY')
    swaps = [log for log in logs if log['topics'][:1] == [V2_SWAP_TOPIC]]
    require(swaps, 'BSC_RECENT_NO_SWAP')
    middle = max(int(log['blockNumber'], 16) for log in swaps)
    return range(middle - 1, middle + 2)


def _capture(window):
    def head(endpoint):
        return {FINAL: rpc(endpoint, HEADER, ['finalized', False], exchange=capture_rpc_reply)}

    with ThreadPoolExecutor(max_workers=2) as workers:
        rows = dict(zip(SOURCES, workers.map(head, SOURCES), strict=True))
        height = min(_ref(source[FINAL])['number_or_slot'] for source in rows.values())
        heights = _window_heights(rows, height, capture=True) if window else [height]

        def pin(endpoint):
            calls = [('eth_chainId', []), (HEADER, ['0x0', False])]
            calls.extend((HEADER, [hex(n), False]) for n in sorted({height, *heights}))
            for method, params in calls:
                rows[endpoint][rpc_request_key(method, params)] = rpc(endpoint, method, params,
                                                                      exchange=capture_rpc_reply)

        list(workers.map(pin, SOURCES))
    return rows


def _anchor(rows, height=None):
    require(rows.keys() == set(SOURCES), 'BSC_RECENT_SOURCES')
    head = min(_ref(source[FINAL])['number_or_slot'] for source in rows.values())
    height = head if height is None else height
    require(136159243 < height <= head, 'BSC_RECENT_HEIGHT')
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


def _blocks(rows, window):
    head = _anchor(rows)
    if not window:
        return [head]
    blocks = [_anchor(rows, n) for n in _window_heights(rows, head['number_or_slot'])]
    require(all(a['hash'] == b['parent_hash'] and a['timestamp_ms'] <= b['timestamp_ms']
                for a, b in zip(blocks, blocks[1:])), 'BSC_RECENT_PARENT')
    return blocks


def _swaps(logs, block):
    return [(log['blockHash'], log['transactionHash'], log['logIndex'], log['topics'], log['data'])
            for log in logs if log['address'] == CASE.static_pool['id']
            and int(log['blockNumber'], 16) == block['number_or_slot']
            and log['topics'][:1] == [V2_SWAP_TOPIC] and not log.get('removed')]


class RecentRPC:
    """Keep the original finalized heads alongside the exact per-source RPC result maps."""

    def __init__(self, path, digest=None, *, window=False):
        self.path = Path(path)
        self.digest = digest
        self.missed = threading.Event()
        if digest is None:
            require(not self.path.exists() and not self.path.is_symlink(), 'BSC_RECENT_EXISTS')
            self.rows = _capture(window)
        else:
            require(not self.path.is_symlink() and factory_archive_digest(self.path) == digest, 'BSC_RECENT_DIGEST')
            self.rows = read_rpc_cache(self.path, MAX_BYTES)
            require(factory_archive_digest(self.path) == digest, 'BSC_RECENT_DIGEST')
        self.blocks = _blocks(self.rows, window)
        self.block = self.blocks[0]

    def advance(self):
        index = self.blocks.index(self.block) + 1
        require(index < len(self.blocks), 'BSC_RECENT_ADVANCE')
        self.block = self.blocks[index]
        return self.block

    def receipts(self, block):
        require(block in self.blocks, 'BSC_RECENT_BLOCK')
        key = rpc_request_key('eth_getBlockReceipts', [block['hash']])
        header = rpc_request_key(HEADER, [hex(block['number_or_slot']), False])
        result = tuple(self.rows[url].get(key) for url in SOURCES)
        hashes = self.rows[SOURCES[0]][header]['transactions']
        for url, receipts in zip(SOURCES, result, strict=True):
            require(isinstance(receipts, list) and self.rows[url][header]['transactions'] == hashes
                    and [r['transactionHash'] for r in receipts] == hashes
                    and all(r['blockHash'] == block['hash'] and int(r['blockNumber'], 16) == block['number_or_slot']
                            and int(r['transactionIndex'], 16) == i for i, r in enumerate(receipts)),
                    'BSC_RECENT_RECEIPTS')
        return result

    def serve(self, stack):
        urls = [proxy(stack, endpoint, lambda: self.block['number_or_slot'], self.rows[endpoint],
                      retain_all=self.digest is None, offline=self.digest is not None, offline_miss=self.missed,
                      allowed_methods=READ_ONLY_METHODS) for endpoint in SOURCES]
        return [urls[0], urls[1].replace('127.0.0.1', 'localhost')]

    def finish(self):
        window = len(self.blocks) == 3
        require(not self.missed.is_set() and _blocks(self.rows, window) == self.blocks
                and self.block == self.blocks[-1], 'BSC_RECENT_INCOMPLETE')
        if window:
            middle = self.blocks[1]
            logs, = [value for key, value in self.rows[SOURCES[0]].items()
                     if key != 'rpc_errors' and json.loads(key)[0] == 'eth_getLogs']
            swaps = _swaps(logs, middle)
            require(swaps and all(s[0] == middle['hash'] for s in swaps), 'BSC_RECENT_SWAP_HASH')
            for block in self.blocks:
                for receipts in self.receipts(block):
                    if block == middle:
                        actual = _swaps((log for receipt in receipts for log in receipt['logs']), middle)
                        require(actual == swaps, 'BSC_RECENT_SWAP_LOGS')
        pool = CASE.static_pool
        expected = {CASE.factory['address'], pool['id'], pool['token0'], pool['token1']}
        proven = {block['hash']: set() for block in self.blocks}
        for source in self.rows.values():
            for key, result in source.items():
                if key == 'rpc_errors':
                    continue
                method, params = json.loads(key)
                require((method in READ_ONLY_METHODS or window and method == 'eth_getLogs')
                        and key == rpc_request_key(method, params), 'BSC_RECENT_REQUEST')
                if method == 'eth_getProof' and result is not None:
                    address, _, anchor = params
                    block = next((b for b in self.blocks if anchor in (
                        dict(blockHash=b['hash'], requireCanonical=True), hex(b['number_or_slot']))), None)
                    require(block and result['address'] == address,
                            'BSC_RECENT_PROOF_ANCHOR')
                    proven[block['hash']].add(address)
        # The owner verifies account and storage paths against this block's state root.
        require(all(expected <= accounts for accounts in proven.values()), 'BSC_RECENT_PROOF_COVERAGE')
        if self.digest is not None:
            require(factory_archive_digest(self.path) == self.digest, 'BSC_RECENT_DIGEST')
            return self.digest
        payload = canonical(self.rows).encode()
        require(len(payload) <= MAX_BYTES, 'BSC_RECENT_SIZE')
        with gzip.open(self.path, 'xb') as stream:
            stream.write(payload)
        return factory_archive_digest(self.path)
