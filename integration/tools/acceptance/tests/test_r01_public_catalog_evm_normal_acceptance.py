"""Declared normal cases cannot disappear, duplicate, or change H silently."""
from pathlib import Path
import sys
import unittest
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

if __name__=='__main__':unittest.main()
