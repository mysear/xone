"""Index pinned Base EIP-1186 replies for verification by the normal owner."""

from copy import deepcopy
from dataclasses import dataclass, field
import hashlib
import json
import os
import re
import stat

from configuration import rpc_operator_digest
from parser_build_manifest import is_hex, require, unique_object


SCOPE = 'BASE_FIXED_SLIPSTREAM_STATE_PROOFS'
MAX_ARCHIVE_BYTES = 128 << 20
MAX_ENTRIES = 8192
MAX_STORAGE_KEYS = 4096
MAX_PROOF_NODES = 1024
ACCOUNT_FIELDS = {'address', 'balance', 'nonce', 'codeHash', 'storageHash', 'accountProof'}
QUANTITY = re.compile(r'0x(?:0|[1-9a-f][0-9a-f]*)')
DATA = re.compile(r'0x[0-9a-fA-F]+')
HOST_LABEL = re.compile(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?')


def _fields(value, expected):
    return isinstance(value, dict) and value.keys() == expected


def _data(value, size):
    return isinstance(value, str) and len(value) == size * 2 + 2 and DATA.fullmatch(value) is not None


def _quantity(value, max_digits):
    return isinstance(value, str) and len(value) <= max_digits + 2 and QUANTITY.fullmatch(value) is not None


def _slot(value):
    if _data(value, 32) or _quantity(value, 64):
        return '0x' + value[2:].lower().zfill(64)
    return None


def _selector_height(selector, by_height, by_hash):
    if isinstance(selector, dict):
        if (not _fields(selector, {'blockHash', 'requireCanonical'})
                or selector['requireCanonical'] is not True or not _data(selector['blockHash'], 32)):
            return None
        return by_hash.get(selector['blockHash'].lower())
    if _data(selector, 32):
        return by_hash.get(selector.lower())
    if _quantity(selector, 16):
        height = int(selector, 16)
        if height in by_height:
            return height
    return None


def _parameters(params, by_height, by_hash):
    if not isinstance(params, list) or len(params) != 3:
        return None
    address, requested, selector = params
    if not _data(address, 20) or not isinstance(requested, list) or len(requested) > MAX_STORAGE_KEYS:
        return None
    height = _selector_height(selector, by_height, by_hash)
    keys = tuple(_slot(value) for value in requested)
    if height is None or None in keys or len(keys) != len(set(keys)):
        return None
    return height, address.lower(), keys


def _proof_nodes(value, *, nonempty=False):
    return (isinstance(value, list) and int(nonempty) <= len(value) <= MAX_PROOF_NODES
            and all(isinstance(node, str) and len(node) % 2 == 0 and DATA.fullmatch(node) is not None
                    for node in value))


def _result(result, address, requested):
    require(_fields(result, ACCOUNT_FIELDS | {'storageProof'})
            and _data(result['address'], 20) and result['address'].lower() == address
            and _quantity(result['nonce'], 16) and _quantity(result['balance'], 64)
            and _data(result['codeHash'], 32) and _data(result['storageHash'], 32)
            and _proof_nodes(result['accountProof'], nonempty=True), 'BASE_FIXED_PROOF_ARCHIVE_ACCOUNT')
    require(isinstance(result['storageProof'], list) and len(result['storageProof']) == len(requested),
            'BASE_FIXED_PROOF_ARCHIVE_STORAGE')
    storage = {}
    for row in result['storageProof']:
        require(_fields(row, {'key', 'value', 'proof'}) and _quantity(row['value'], 64)
                and _proof_nodes(row['proof']), 'BASE_FIXED_PROOF_ARCHIVE_STORAGE')
        key = _slot(row['key'])
        require(key is not None and key not in storage, 'BASE_FIXED_PROOF_ARCHIVE_STORAGE_KEYS')
        storage[key] = dict(row, key=key)
    require(storage.keys() == set(requested), 'BASE_FIXED_PROOF_ARCHIVE_STORAGE_KEYS')
    account = {name: result[name] for name in ACCOUNT_FIELDS}
    account['address'] = address
    return account, storage


@dataclass(frozen=True)
class BaseFixedProofArchive:
    raw: bytes = field(repr=False)
    sha256: str
    source_host_sha256: str
    source_operator_sha256: str
    _by_height: dict = field(repr=False)
    _by_hash: dict = field(repr=False)
    _accounts: dict = field(repr=False)

    def lookup(self, params):
        """Return the pinned account and exact requested storage proofs, or no match."""
        request = _parameters(params, self._by_height, self._by_hash)
        if request is None:
            return None
        height, address, keys = request
        account = self._accounts.get((height, address))
        if account is None:
            return None
        metadata, storage = account
        if any(key not in storage for key in keys):
            return None
        return deepcopy(dict(metadata, storageProof=[storage[key] for key in keys]))


def _archive_bytes(path, sha256):
    require(is_hex(sha256) and sha256 != '0' * 64, 'BASE_FIXED_PROOF_ARCHIVE_DIGEST')
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW)
        with os.fdopen(fd, 'rb') as source:
            metadata = os.fstat(source.fileno())
            require(stat.S_ISREG(metadata.st_mode) and 0 < metadata.st_size <= MAX_ARCHIVE_BYTES,
                    'BASE_FIXED_PROOF_ARCHIVE_FILE')
            raw = source.read(MAX_ARCHIVE_BYTES + 1)
    except OSError:
        raise ValueError('BASE_FIXED_PROOF_ARCHIVE_FILE') from None
    require(0 < len(raw) <= MAX_ARCHIVE_BYTES, 'BASE_FIXED_PROOF_ARCHIVE_FILE')
    require(hashlib.sha256(raw).hexdigest() == sha256, 'BASE_FIXED_PROOF_ARCHIVE_DIGEST')
    return raw


def _rpc_id(value):
    return type(value) is int and -(1 << 53) < value < 1 << 53 or isinstance(value, str) and 0 < len(value) <= 128


def load_base_fixed_proof_archive(path, sha256, *, chain, genesis, anchors):
    """Check exact request/reply provenance and structure. The owner verifies the trie proofs."""
    require(chain == 'evm:8453' and _data(genesis, 32) and isinstance(anchors, dict) and anchors
            and all(type(height) is int and 0 < height < 1 << 64 and _data(block_hash, 32)
                    for height, block_hash in anchors.items()), 'BASE_FIXED_PROOF_ARCHIVE_ANCHORS')
    by_height = {height: block_hash.lower() for height, block_hash in anchors.items()}
    by_hash = {block_hash: height for height, block_hash in by_height.items()}
    require(len(by_height) == len(by_hash), 'BASE_FIXED_PROOF_ARCHIVE_ANCHORS')
    raw = _archive_bytes(path, sha256)
    try:
        value = json.loads(raw, object_pairs_hook=unique_object)
    except (ValueError, RecursionError):
        raise ValueError('BASE_FIXED_PROOF_ARCHIVE_JSON') from None
    require(_fields(value, {'version', 'scope', 'chain_key', 'genesis_hash', 'source_host', 'proofs'})
            and type(value['version']) is int and value['version'] == 1 and value['scope'] == SCOPE
            and value['chain_key'] == chain and value['genesis_hash'] == genesis,
            'BASE_FIXED_PROOF_ARCHIVE_SCOPE')
    source_host = value['source_host']
    require(isinstance(source_host, str) and len(source_host) <= 253
            and all(HOST_LABEL.fullmatch(label) for label in source_host.split('.')),
            'BASE_FIXED_PROOF_ARCHIVE_SOURCE')
    require(isinstance(value['proofs'], list) and 0 < len(value['proofs']) <= MAX_ENTRIES,
            'BASE_FIXED_PROOF_ARCHIVE_ENTRIES')
    accounts = {}
    for entry in value['proofs']:
        require(_fields(entry, {'block_number', 'block_hash', 'request', 'response'})
                and type(entry['block_number']) is int and entry['block_number'] in by_height
                and _data(entry['block_hash'], 32) and entry['block_hash'].lower() == by_height[entry['block_number']],
                'BASE_FIXED_PROOF_ARCHIVE_ENTRY_ANCHOR')
        request, response = entry['request'], entry['response']
        require(_fields(request, {'jsonrpc', 'id', 'method', 'params'}) and request['jsonrpc'] == '2.0'
                and request['method'] == 'eth_getProof' and _rpc_id(request['id']), 'BASE_FIXED_PROOF_ARCHIVE_REQUEST')
        params = _parameters(request['params'], by_height, by_hash)
        require(params is not None and params[0] == entry['block_number'], 'BASE_FIXED_PROOF_ARCHIVE_REQUEST_ANCHOR')
        require(_fields(response, {'jsonrpc', 'id', 'result'}) and response['jsonrpc'] == '2.0'
                and type(response['id']) is type(request['id']) and response['id'] == request['id'],
                'BASE_FIXED_PROOF_ARCHIVE_RESPONSE')
        height, address, keys = params
        account, storage = _result(response['result'], address, keys)
        metadata, combined = accounts.setdefault((height, address), (account, {}))
        require(metadata == account and all(key not in combined or combined[key] == row for key, row in storage.items()),
                'BASE_FIXED_PROOF_ARCHIVE_CONFLICT')
        combined.update(storage)
    return BaseFixedProofArchive(raw, sha256, hashlib.sha256(source_host.encode()).hexdigest(),
                                 rpc_operator_digest(source_host), by_height, by_hash, accounts)
