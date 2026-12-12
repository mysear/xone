"""Extra parser getters are scoped to one call context and one proven block."""
import json
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from grid_parser_rpc import GridRPC, StageFixedRPC
from r01_fixed_evm_replay import ARCHIVES, BASE, HISTORY, ROOT, unpack
from r01_public_catalog import load_json, sha256
from r01_public_catalog_evm_process import FixedRPC


class ParserRPCTest(unittest.TestCase):
    def setUp(self):
        self.pair = '0x' + '11' * 20
        self.token = '0x' + '22' * 20
        self.anchor = {'blockHash': '0x' + '33' * 32, 'requireCanonical': True}
        self.call = {'from': self.pair, 'to': self.token, 'data': '0x70a08231' + self.pair[2:].zfill(64)}
        self.pool = {'protocol': 'aerodrome-v2-volatile', 'pool_id': self.pair,
                     'token0': self.token, 'token1': '0x' + '44' * 20}
        self.header = {'hash': self.anchor['blockHash'], 'stateRoot': '0x' + '55' * 32}
        self.evidence = dict(archive_id='base-aerodrome-v2', pool=self.pair, traces=[],
                             missing=[], block_hash=self.header['hash'], state_root=self.header['stateRoot'])
        for index in range(2):
            token = self.pool[f'token{index}']
            self.evidence[f'token{index}'] = token
            self.evidence[f'raw_balance{index}'] = str(5 + index)
            self.evidence['traces'].append(dict(self.call, to=token, result=f'0x{5+index:064x}',
                                                code_sha256={token: 'runtime'}, storage={'slot': 'value'}))

    def build(self):
        report = {'id': 'base-aerodrome-v2', 'fixed_H': self.header,
                  'parser_baseline': {'body': {'pools': [self.pool]}}}
        header = self.header
        def init(rpc, *args):
            rpc.header = header
        with patch.object(StageFixedRPC, '__init__', init):
            return GridRPC(None, {}, [], None, [], report, self.evidence)

    def test_balance_call_binds_sender_and_canonical_block(self):
        rpc = self.build()
        self.assertEqual(rpc.dispatch('eth_call', [self.call, self.anchor]), f'0x{5:064x}')
        for mutation in [dict(self.call, **{'from': self.token}), dict(self.call, gas='0x1'),
                         {k: v for k, v in self.call.items() if k != 'from'}]:
            with self.assertRaisesRegex(ValueError, 'CALL_CONTEXT'):
                rpc.dispatch('eth_call', [mutation, self.anchor])
        for wrong in ['0x1', dict(self.anchor, requireCanonical=False), dict(self.anchor, blockHash='0xff')]:
            with self.assertRaises(ValueError):
                rpc.dispatch('eth_call', [self.call, wrong])

    def test_missing_evidence_never_falls_back_to_reserves(self):
        self.evidence['missing'] = ['MISSING_FACTORY_PAIR_FORWARD_PROOF']
        with self.assertRaisesRegex(ValueError, 'INCOMPLETE'):
            self.build()
        self.evidence['missing'] = []
        self.evidence['raw_balance0'] = '0'
        with self.assertRaisesRegex(ValueError, 'GETTER_EVIDENCE'):
            self.build()

    def test_native_proof_returns_only_requested_proven_keys(self):
        rpc = self.build()
        slot = {'key': '0x0c', 'value': '0x1'}
        rpc.proofs[self.pair] = {'storageProof': [slot, {'key': '0x6', 'value': '0x2'}]}
        self.assertEqual(rpc.dispatch('eth_getProof', [self.pair, ['0xc'], self.anchor])['storageProof'], [slot])
        for slots in [['0xd'], ['0xc', '0x0c']]:
            with self.assertRaisesRegex(ValueError, 'MISSING_STORAGE_PROOF'):
                rpc.dispatch('eth_getProof', [self.pair, slots, self.anchor])


class BSCReceiptTest(unittest.TestCase):
    def test_original_receipt_archive_and_mutations(self):
        archive = 'fixed-evm-2026-11-28.tar.gz'
        with TemporaryDirectory() as directory:
            root = Path(directory)
            unpack(BASE / 'evidence' / archive, ARCHIVES[archive], workspace=root)
            source = root / HISTORY.relative_to(ROOT) / 'bsc-v2-getter-seed.umiwliu4'
            with patch('grid_parser_rpc.ROOT', root), patch('r01_public_catalog_evm_process.ROOT', root):
                replay = GridRPC.__new__(GridRPC)
                FixedRPC.__init__(replay, source, {}, [])
                replay.extra_receipts = {}
                replay.lock = None
                replay._bsc_receipts(source)
                block = replay.header
                rows = replay.dispatch('eth_getBlockReceipts', [block['hash']])
                self.assertEqual(len(rows), 102)
                for tx, receipt in zip(block['transactions'], rows, strict=True):
                    self.assertEqual(replay.dispatch('eth_getTransactionReceipt', [tx['hash']]), receipt)

                binding_path = source / 'receipt-input.json'
                binding = load_json(binding_path)
                raw = root / binding['receipts']['path']
                wire = load_json(raw)
                raw.write_bytes(raw.read_bytes() + b' ')
                with self.assertRaisesRegex(ValueError, 'BLOB_HASH'):
                    replay._bsc_receipts(source)
                wire['response']['result'][0]['blockHash'] = block['parentHash']
                raw.write_text(json.dumps(wire))
                binding['receipts']['sha256'] = sha256(raw.read_bytes())
                binding_path.write_text(json.dumps(binding))
                with self.assertRaisesRegex(ValueError, 'BSC_RECEIPT_POSITION'):
                    replay._bsc_receipts(source)
