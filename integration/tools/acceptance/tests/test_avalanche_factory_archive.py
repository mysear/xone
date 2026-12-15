from copy import deepcopy
import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import avalanche_factory_archive as archive
from r02_public_factory_process import CASES, rpc_request_key


class AvalancheFactoryArchiveTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / 'factory.json'
        self.case = case = CASES[archive.CASE]
        pins = {case.probe_height: case.probe_hash, case.creation_height: case.creation_hash,
                case.quote_height: case.quote_hash}
        pins.update(enumerate(case.quote_successors, case.quote_height + 1))
        previous = '0x' + '0' * 64
        headers = {}
        for height in range(32617459, 32617511):
            block = pins.get(height, f'0x{height:064x}')
            key = rpc_request_key('eth_getBlockByNumber', [hex(height), False])
            headers[key] = dict(number=hex(height), hash=block, parentHash=previous)
            previous = block
        self.recorded = {source: deepcopy(headers) for source in case.sources}
        self.code_digest = hashlib.sha256(b'abc').hexdigest()
        rows = [dict(row, response=dict(jsonrpc='2.0', id=row['height'], result='0x616263'))
                for row in archive._requests(case, self.recorded)]
        self.data = dict(version=1, case=archive.CASE, rows=rows)

    def load(self, data, digest=None):
        raw = json.dumps(data).encode()
        self.path.write_bytes(raw)
        archive.load_archive(self.path, digest or hashlib.sha256(raw).hexdigest(), self.case,
                             self.recorded, self.code_digest)

    def test_two_sources_and_no_overwrite(self):
        self.load(self.data)
        for source in self.recorded.values():
            self.assertEqual(len(source), 104)
            key = rpc_request_key('eth_getCode', [self.case.static_pool['v3']['expected_factory'],
                                                 dict(blockHash=self.case.quote_hash, requireCanonical=True)])
            self.assertEqual(source[key], '0x616263')
        with self.assertRaisesRegex(ValueError, 'COLLISION'):
            self.load(self.data)

    def test_reject_changed_evidence_before_mutation(self):
        original = deepcopy(self.recorded)
        with self.assertRaisesRegex(ValueError, 'DIGEST'):
            self.load(self.data, '0' * 64)
        changes = [
            lambda r: r.update(source=self.case.sources[0]),
            lambda r: r.update(height=self.case.quote_height),
            lambda r: r['request']['params'].__setitem__(0, '0x' + 'f' * 40),
            lambda r: r['request']['params'][1].update(blockHash=self.case.quote_hash),
            lambda r: r['request']['params'][1].update(requireCanonical=1),
            lambda r: r['response'].update(result='0x616264'),
            lambda r: r['response'].update(id=0),
            lambda r: r['response'].update(error={'code': -32000}),
        ]
        for i, change in enumerate(changes):
            with self.subTest(change=i):
                data = deepcopy(self.data)
                change(data['rows'][-1])
                with self.assertRaises(ValueError):
                    self.load(data)
                self.assertEqual(self.recorded, original)
        self.data['rows'].pop()
        with self.assertRaisesRegex(ValueError, 'COVERAGE'):
            self.load(self.data)

    def test_reject_discontinuous_or_disagreeing_headers(self):
        key = rpc_request_key('eth_getBlockByNumber', [hex(self.case.quote_height - 1), False])
        for url in self.case.sources:
            self.recorded[url][key]['hash'] = '0x' + 'b' * 64
            with self.assertRaisesRegex(ValueError, 'HEADERS'):
                self.load(self.data)


if __name__ == '__main__':
    unittest.main()
