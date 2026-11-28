"""Declared normal cases cannot disappear, duplicate, or change H silently."""
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
TOOLS=Path(__file__).resolve().parents[1]
sys.path.insert(0,str(TOOLS))
import r01_public_catalog_evm_normal_acceptance as stage

class DeclaredNormalScopeTests(unittest.TestCase):
    def test_missing_duplicate_and_unlisted_cases_are_rejected(self):
        rows = [{'id': case_id} for case_id in sorted(stage.IDS)]
        entries = [row.copy() for row in rows]
        self.assertEqual(stage.scope_errors(rows,entries),[])
        self.assertTrue(stage.scope_errors(rows,entries[:-1]))
        self.assertTrue(stage.scope_errors(rows,entries+[entries[0]]))
        self.assertTrue(stage.scope_errors(rows,entries+[{'id':'lfj-liquidity-book'}]))
        self.assertIn('NORMAL_EXPECTED_DECLARED_SCOPE', stage.scope_errors(rows[:-2], entries[:-2]))
        self.assertIn('NORMAL_EXPECTED_DECLARED_SCOPE', stage.scope_errors(rows + rows[:1], entries))

    def test_old_sealed_bytes_remain_unchanged(self):
        self.assertGreater(stage.sealed_check(),2000)

    def test_rewritten_inventory_cannot_authorize_rewritten_input(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            data = root / 'data'
            data.mkdir()
            sample = data / 'fixture.json'
            seal = root / 'sealed-inputs.json'

            def write_dataset(payload):
                sample.write_bytes(payload)
                seal.write_text(json.dumps({
                    'directory': 'data',
                    'files': [{'path': 'data/fixture.json', 'sha256': stage.sha256(payload)}],
                    'manifests': [],
                }))

            write_dataset(b'{"value":1}')
            pin = {'path': seal.name, 'sha256': stage.sha256(seal.read_bytes())}
            with patch.multiple(stage, ROOT=root, CORETH_BINDING_INVENTORY=pin):
                self.assertEqual(stage.sealed_check(), 1)
                write_dataset(b'{"value":2}')
                with self.assertRaisesRegex(ValueError, 'BLOB_HASH:sealed-inputs.json'):
                    stage.sealed_check()

if __name__=='__main__':unittest.main()
