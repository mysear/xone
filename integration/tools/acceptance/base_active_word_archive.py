"""Pinned extra Base tick reads. Preserve the original parser RPC capture unchanged."""
import hashlib
import json
import os
import re
import threading

from grid_parity import parse_json, require
from r02_public_factory_process import SLIPSTREAM_ORIGIN, capture_rpc_reply, rpc_request_key
from slipstream_history_window import ACTIVE, ACTIVE_NEW_POOL
from slipstream_history_witness import _aggregate


PRIMARY = 'https://mainnet.base.org'
GETTERS = 'https://base.gateway.tenderly.co'
PROOF = 'https://base-mainnet.g.alchemy.com/public'
MULTICALL = '0xca11bde05977b3631167028862be2a173976ca11'
MAX_BYTES = 128 << 20


def _getter(call, anchor):
    data = call.get('data', '')
    require(isinstance(data, str), 'WORD_CALL_DATA')
    if call.get('to') == ACTIVE_NEW_POOL:
        require(call == dict(to=ACTIVE_NEW_POOL, data=data, **{'from': SLIPSTREAM_ORIGIN})
                and data in {f'0x5339c296{(1 << 256) + n:064x}' for n in (-9, -7)}, 'WORD_BITMAP')
        return 1
    # Re-encode the complete Multicall to reject extra targets, selectors or trailing data.
    require(re.fullmatch('0x252dba42[0-9a-f]{128,}', data), 'WORD_MULTICALL')
    count = int(data[74:138], 16)
    # The thin V3 reader takes 64 ticks, then Slipstream reads full state in groups of 128.
    require(1 <= count <= 128 and len(data) == 138 + 384 * count,
            f'WORD_BATCH_SIZE:{count}:{len(data)}')
    selectors = []
    for index in range(count):
        start = 138 + count * 64 + index * 320 + 192
        tick = int(data[start + 8:start + 72], 16) - (1 << 256)
        require(tick % 100 == 0 and tick // 25600 in (-9, -8, -7), 'WORD_TICK')
        selectors.append(f'0xf30dba93{(1 << 256) + tick:064x}')
    require(call == _aggregate(MULTICALL, ACTIVE_NEW_POOL, anchor, selectors)['params'][0], 'WORD_MULTICALL')
    return 3 + 12 * count


def _scope(source, method, params):
    require(isinstance(params, list) and params and isinstance(params[-1], dict)
            and params[-1].get('requireCanonical') is True and params[-1].get('blockHash') in ACTIVE.current_hashes
            and set(params[-1]) == {'blockHash', 'requireCanonical'}, 'WORD_ANCHOR')
    if source == PROOF:
        require(method == 'eth_getProof' and len(params) == 3 and params[0] == ACTIVE_NEW_POOL
                and isinstance(params[1], list) and 0 < len(params[1]) <= 256
                and all(isinstance(k, str) and re.fullmatch('0x[0-9a-f]{64}', k) for k in params[1])
                and len(set(params[1])) == len(params[1]), 'WORD_PROOF_SCOPE')
        return PROOF, None
    require(source in (PRIMARY, GETTERS) and method == 'eth_call' and len(params) == 2
            and isinstance(params[0], dict), 'WORD_GETTER_SCOPE')
    return GETTERS, _getter(*params)


def _result(reply, request, width):
    require(isinstance(reply, dict) and reply.get('jsonrpc') == '2.0' and type(reply.get('id')) is int
            and reply['id'] == request['id'] and 'error' not in reply, 'WORD_RPC_REPLY')
    value = reply.get('result')
    if width is None:
        require(isinstance(value, dict) and value.get('address') == ACTIVE_NEW_POOL and value.get('accountProof')
                and isinstance(value.get('storageProof'), list)
                and [slot.get('key') for slot in value['storageProof']] == request['params'][1], 'WORD_PROOF_KEYS')
    else:
        require(isinstance(value, str) and len(value) == 2 + 64 * width
                and re.fullmatch('0x[0-9a-fA-F]+', value), 'WORD_GETTER_RESULT')
    # The normal Go owner verifies the ABI, code and Merkle paths against the block root.
    return value


class WordArchive:
    """Append only requests missing from the fixed archive. A supplied digest disables all network reads."""

    def __init__(self, path, digest, recorded):
        self.path, self.recorded = path, recorded
        self.online = digest is None
        self.lock = threading.Lock()
        self.extra, self.used = {}, set()
        require(not path.is_symlink(), 'WORD_ARCHIVE_PATH')
        if self.online and not path.exists():
            path.touch(mode=0o600, exist_ok=False)
        require(path.is_file() and path.stat().st_size <= MAX_BYTES, 'WORD_ARCHIVE_SIZE')
        raw = path.read_bytes()
        self.hasher = hashlib.sha256(raw)
        require(self.online or (raw and self.hasher.hexdigest() == digest), 'WORD_ARCHIVE_DIGEST')
        require(not raw or raw.endswith(b'\n'), 'WORD_ARCHIVE_TRUNCATED')
        for line in raw.splitlines():
            row = parse_json(line)
            source, request = row['proxy'], row['request']
            method, params = request['method'], request['params']
            url, width = _scope(source, method, params)
            key = rpc_request_key(method, params)
            require(row['source'] == url and type(request['id']) is int and request == dict(
                jsonrpc='2.0', method=method, params=params, id=len(self.extra) + 1)
                and (source, key) not in self.extra and key not in recorded[source]
                and key not in recorded[source].get('rpc_errors', {}), 'WORD_ARCHIVE_ENTRY')
            self.extra[source, key] = _result(row['reply'], request, width)

    def fill(self, source, requests):
        with self.lock:
            for item in requests:
                method, params = item['method'], item.get('params', [])
                key = rpc_request_key(method, params)
                cache = self.recorded[source]
                if key in cache or key in cache.get('rpc_errors', {}) or method == 'eth_blockNumber':
                    continue
                identity = source, key
                if identity not in self.extra:
                    require(self.online, 'WORD_ARCHIVE_MISSING:' + method)
                    url, width = _scope(source, method, params)
                    request = dict(jsonrpc='2.0', method=method, params=params, id=len(self.extra) + 1)
                    reply = capture_rpc_reply(url, request, method)
                    value = _result(reply, request, width)
                    row = dict(proxy=source, source=url, request=request, reply=reply)
                    line = json.dumps(row, separators=(',', ':')).encode() + b'\n'
                    require(self.path.stat().st_size + len(line) <= MAX_BYTES, 'WORD_ARCHIVE_SIZE')
                    with self.path.open('ab') as stream:
                        stream.write(line)
                        stream.flush()
                        os.fsync(stream.fileno())
                    self.hasher.update(line)
                    self.extra[identity] = value
                cache[key] = self.extra[identity]
                self.used.add(identity)

    def finish(self):
        digest = self.hasher.hexdigest()
        require(self.used and self.used == self.extra.keys()
                and hashlib.sha256(self.path.read_bytes()).hexdigest() == digest, 'WORD_ARCHIVE_COVERAGE')
        return digest
