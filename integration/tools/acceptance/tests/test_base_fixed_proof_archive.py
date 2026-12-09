"""Exercise the archive's structure and pinning. Trie verification belongs to the owner."""

from copy import deepcopy
from hashlib import sha256
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch


sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import base_fixed_proof_archive as archive


CHAIN = 'evm:8453'
GENESIS = '0x' + 'aa' * 32
FIRST, LAST = 48157126, 48157130
ANCHORS = {FIRST: '0x' + '11' * 32, LAST: '0x' + '22' * 32}
ADDRESS = '0x' + 'ab' * 20
OTHER = '0x' + 'cd' * 20
HOST = 'base-mainnet.blastapi.io'


def slot(number):
    return f'0x{number:064x}'


def proof(*keys, height=FIRST, address=ADDRESS, selector=None, identifier=1):
    if selector is None:
        selector = hex(height)
    return dict(block_number=height, block_hash=ANCHORS[height],
                request=dict(jsonrpc='2.0', id=identifier, method='eth_getProof', params=[address, list(keys), selector]),
                response=dict(jsonrpc='2.0', id=identifier, result=dict(
                    address=address, nonce='0x0', balance='0x17', codeHash='0x' + 'd' * 64,
                    storageHash='0x' + 'e' * 64, accountProof=['0xc0'],
                    storageProof=[dict(key=key, value='0x0', proof=['0xc1']) for key in keys])))


def bundle(*proofs):
    return dict(version=1, scope=archive.SCOPE, chain_key=CHAIN, genesis_hash=GENESIS,
                source_host=HOST, proofs=list(proofs))


class BaseFixedProofArchiveTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / 'proofs.json'

    def load(self, value, *, pin=None, anchors=None):
        raw = value if isinstance(value, bytes) else json.dumps(value).encode()
        self.path.write_bytes(raw)
        return archive.load_base_fixed_proof_archive(
            self.path, pin or sha256(raw).hexdigest(), chain=CHAIN, genesis=GENESIS,
            anchors=ANCHORS if anchors is None else anchors)

    def test_merges_pinned_slots_in_request_order_without_mutating_archive(self):
        fixed = {'blockHash': ANCHORS[FIRST], 'requireCanonical': True}
        value = bundle(proof('0x1'), proof(slot(2), address=ADDRESS.upper().replace('0X', '0x'),
                                           selector=fixed, identifier='request-2'),
                       proof('0x1', '0x2', height=LAST))
        loaded = self.load(value)
        original = self.path.read_bytes()
        self.assertEqual((loaded.raw, loaded.sha256, loaded.source_host_sha256),
                         (original, sha256(original).hexdigest(), sha256(HOST.encode()).hexdigest()))
        self.assertEqual(loaded.source_operator_sha256, sha256(b'alchemy.com').hexdigest())
        for selector in (hex(FIRST), ANCHORS[FIRST], fixed):
            with self.subTest(selector=selector):
                params = [ADDRESS, [slot(2), '0x1'], selector]
                result = loaded.lookup(params)
                self.assertEqual([row['key'] for row in result['storageProof']], [slot(2), slot(1)])
                self.assertEqual(result['accountProof'], ['0xc0'])
                result['accountProof'].clear()
                result['storageProof'][0]['proof'].clear()
                fresh = loaded.lookup(params)
                self.assertEqual(fresh['accountProof'], ['0xc0'])
                self.assertEqual(fresh['storageProof'][0]['proof'], ['0xc1'])
        self.assertEqual(loaded.lookup([ADDRESS, [], ANCHORS[FIRST]])['storageProof'], [])

    def test_limits_slots_per_rpc_request_and_accumulates_multiple_batches(self):
        with patch.object(archive, 'MAX_STORAGE_KEYS', 2):
            loaded = self.load(bundle(proof('0x1', '0x2'), proof('0x3', '0x4')))
            result = loaded.lookup([ADDRESS, ['0x4', '0x1'], hex(FIRST)])
            self.assertEqual([row['key'] for row in result['storageProof']], [slot(4), slot(1)])
            self.assertIsNone(loaded.lookup([ADDRESS, ['0x1', '0x2', '0x3'], hex(FIRST)]))
            with self.assertRaisesRegex(ValueError, 'ARCHIVE_REQUEST_ANCHOR'):
                self.load(bundle(proof('0x1', '0x2', '0x3')))

    def test_returns_no_result_for_wrong_pin_account_or_incomplete_slot_set(self):
        loaded = self.load(bundle(proof('0x1'), proof('0x2', height=LAST)))
        for params in ([ADDRESS, ['0x2'], hex(FIRST)], [ADDRESS, ['0x1', '0x2'], hex(FIRST)],
                       [ADDRESS, ['0x1', slot(1)], hex(FIRST)], [OTHER, ['0x1'], hex(FIRST)],
                       [ADDRESS, ['0x1'], hex(FIRST - 1)], [ADDRESS, ['0x1'], 'latest'],
                       [ADDRESS, ['0x1'], '0x' + '77' * 32],
                       [ADDRESS, ['0x1'], {'blockHash': ANCHORS[FIRST], 'requireCanonical': 1}],
                       [ADDRESS, ['0x1'], {'blockHash': ANCHORS[FIRST]}],
                       [ADDRESS, ['0x1'], {'blockHash': ANCHORS[FIRST], 'requireCanonical': True,
                                          'blockNumber': hex(FIRST)}]):
            with self.subTest(params=params):
                self.assertIsNone(loaded.lookup(params))

    def test_rejects_digest_duplicate_json_scope_and_non_regular_input(self):
        value = bundle(proof())
        with self.assertRaisesRegex(ValueError, 'ARCHIVE_DIGEST'):
            self.load(value, pin='1' * 64)
        with self.assertRaisesRegex(ValueError, 'ARCHIVE_JSON'):
            self.load(b'{"version":1,' + json.dumps(value).encode()[1:])
        for name, replacement in (('version', True), ('chain_key', 'evm:1'), ('genesis_hash', ANCHORS[LAST]),
                                  ('scope', 'unrelated'), ('source_host', 'https://example.org/token')):
            with self.subTest(name=name), self.assertRaises(ValueError):
                self.load(dict(value, **{name: replacement}))
        with patch.object(archive, 'MAX_ARCHIVE_BYTES', 8), self.assertRaisesRegex(ValueError, 'ARCHIVE_FILE'):
            self.load(value)
        real = self.path.with_name('real.json')
        self.path.rename(real)
        self.path.symlink_to(real)
        with self.assertRaisesRegex(ValueError, 'ARCHIVE_FILE'):
            archive.load_base_fixed_proof_archive(self.path, sha256(real.read_bytes()).hexdigest(),
                                                  chain=CHAIN, genesis=GENESIS, anchors=ANCHORS)

    def test_rejects_wrong_entry_request_and_reply_binding(self):
        for reason, modify in (
            ('ENTRY_ANCHOR', lambda p: p.update(block_hash=ANCHORS[LAST])),
            ('REQUEST_ANCHOR', lambda p: p['request']['params'].__setitem__(2, hex(LAST))),
            ('REQUEST', lambda p: p['request'].update(method='eth_getBlockByNumber')),
            ('REQUEST', lambda p: p['request'].update(id=True)),
            ('RESPONSE', lambda p: p['response'].update(id=True)),
            ('RESPONSE', lambda p: p['response'].update(id='1')),
            ('RESPONSE', lambda p: p['response'].update(error=dict(code=-32602))),
            ('ACCOUNT', lambda p: p['response']['result'].update(address=OTHER)),
            ('ACCOUNT', lambda p: p['response']['result'].update(accountProof=['0xabc'])),
            ('STORAGE_KEYS', lambda p: p['response']['result']['storageProof'][0].update(key='0x3')),
            ('STORAGE', lambda p: p['response']['result']['storageProof'].pop()),
        ):
            invalid = proof('0x1', '0x2')
            modify(invalid)
            with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, f'ARCHIVE_{reason}'):
                self.load(bundle(invalid))
        duplicated = proof('0x1', slot(1))
        with self.assertRaisesRegex(ValueError, 'ARCHIVE_REQUEST_ANCHOR'):
            self.load(bundle(duplicated))

    def test_only_merges_compatible_account_and_storage_proofs(self):
        first = proof('0x1')
        same = proof(slot(1), '0x2', identifier=2)
        self.assertIsNotNone(self.load(bundle(first, same)).lookup([ADDRESS, ['0x2'], hex(FIRST)]))
        for field, replacement in (('accountProof', ['0xc2']), ('nonce', '0x1'),
                                   ('codeHash', '0x' + '8' * 64), ('storageHash', '0x' + '9' * 64)):
            conflicting = deepcopy(same)
            conflicting['response']['result'][field] = replacement
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'ARCHIVE_CONFLICT'):
                self.load(bundle(first, conflicting))
        same['response']['result']['storageProof'][0]['value'] = '0x1'
        with self.assertRaisesRegex(ValueError, 'ARCHIVE_CONFLICT'):
            self.load(bundle(first, same))


if __name__ == '__main__':
    unittest.main()
