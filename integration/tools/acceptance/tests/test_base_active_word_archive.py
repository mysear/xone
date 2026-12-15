from copy import deepcopy
import hashlib
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import base_active_word_archive as archive
from slipstream_history_witness import _aggregate


class WordArchiveTest(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / 'words.jsonl'
        self.anchor = dict(blockHash=archive.ACTIVE.current_hashes[0], requireCanonical=True)
        self.call = dict(method='eth_call', params=[dict(
            to=archive.ACTIVE_NEW_POOL, data=f'0x5339c296{2**256 - 9:064x}',
            **{'from': archive.SLIPSTREAM_ORIGIN}), self.anchor])
        self.slot = '0x' + 'f' * 64
        self.proof = dict(method='eth_getProof', params=[archive.ACTIVE_NEW_POOL, [self.slot], self.anchor])

    @staticmethod
    def recorded():
        return {archive.PRIMARY: {}, archive.PROOF: {}}

    def fetch(self, url, request, method):
        if method == 'eth_call':
            self.assertEqual(url, archive.GETTERS)
            value = '0x' + '0' * 64
        else:
            self.assertEqual(url, archive.PROOF)
            value = dict(address=archive.ACTIVE_NEW_POOL, accountProof=['0x00'], storageProof=[dict(key=self.slot)])
        return dict(jsonrpc='2.0', id=request['id'], result=value)

    def test_capture_resume_and_offline(self):
        records = self.recorded()
        with patch.object(archive, 'capture_rpc_reply', side_effect=self.fetch) as rpc:
            start = archive.WordArchive(self.path, None, self.recorded())
            start.fill(archive.PRIMARY, [self.call])
            resume = archive.WordArchive(self.path, None, records)
            resume.fill(archive.PRIMARY, [self.call, self.call])
            resume.fill(archive.PROOF, [self.proof])
            digest = resume.finish()
            self.assertEqual(rpc.call_count, 2)
            offline = self.recorded()
            replay = archive.WordArchive(self.path, digest, offline)
            replay.fill(archive.PROOF, [self.proof])
            with self.assertRaisesRegex(ValueError, 'COVERAGE'):
                replay.finish()
            replay.fill(archive.PRIMARY, [self.call])
            self.assertEqual(records, offline)
            self.assertEqual(replay.finish(), digest)
            missing = deepcopy(self.call)
            missing['params'][1]['blockHash'] = archive.ACTIVE.current_hashes[1]
            with self.assertRaisesRegex(ValueError, 'MISSING'):
                replay.fill(archive.PRIMARY, [missing])
            self.assertEqual(rpc.call_count, 2)
            self.path.write_bytes(self.path.read_bytes() + b'\n')
            with self.assertRaisesRegex(ValueError, 'DIGEST'):
                archive.WordArchive(self.path, digest, self.recorded())

    def test_unapproved_rpc_never_sent(self):
        supplement = archive.WordArchive(self.path, None, self.recorded())
        with patch.object(archive, 'capture_rpc_reply') as rpc:
            for src, item, edit in (
                (archive.PRIMARY, self.call, lambda p: p[1].update(requireCanonical=1)),
                (archive.PRIMARY, self.call, lambda p: p[1].update(blockHash='other')),
                (archive.PRIMARY, self.call, lambda p: p[0].update(data='0x3850c7bd')),
                (archive.PRIMARY, self.call, lambda p: p[0].update(to=archive.MULTICALL)),
                (archive.PROOF, self.proof, lambda p: p.__setitem__(0, 'other')),
                (archive.PROOF, self.proof, lambda p: p[1].append(self.slot)),
            ):
                bad = deepcopy(item)
                edit(bad['params'])
                with self.assertRaises(ValueError):
                    supplement.fill(src, [bad])
            rpc.assert_not_called()

    def test_tick_groups_and_nested_calls(self):
        for n in (13, 64, 128):
            selectors = [f'0xf30dba93{2**256 - 204800 + 100*i:064x}' for i in range(n)]
            query = _aggregate(archive.MULTICALL, archive.ACTIVE_NEW_POOL, self.anchor, selectors)
            self.assertEqual(archive._getter(*query['params']), 3 + n * 12)
            call = query['params'][0]
            for old in ('f30dba93', archive.ACTIVE_NEW_POOL[2:]):
                with self.assertRaisesRegex(ValueError, 'MULTICALL'):
                    archive._getter(dict(call, data=call['data'].replace(old, '0'*len(old), 1)), self.anchor)

    def test_rehashed_source_and_proof_rejected(self):
        arch = archive.WordArchive(self.path, None, self.recorded())
        with patch.object(archive, 'capture_rpc_reply', side_effect=self.fetch):
            arch.fill(archive.PROOF, [self.proof])
        row = json.loads(self.path.read_bytes())
        for edit in (lambda r: r.update(source=archive.GETTERS),
                     lambda r: r['reply']['result'].update(address='other'),
                     lambda r: r['reply']['result']['storageProof'][0].update(key='wrong')):
            bad = deepcopy(row)
            edit(bad)
            data = json.dumps(bad).encode() + b'\n'
            self.path.write_bytes(data)
            with self.assertRaises(ValueError):
                archive.WordArchive(self.path, hashlib.sha256(data).hexdigest(), self.recorded())
