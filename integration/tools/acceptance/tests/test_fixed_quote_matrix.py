"""Matrix accounting independent of optional local archives."""
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import fixed_quote_matrix as matrix
from quote_window_coverage import PROFILE_FAMILIES, SOLANA_FAMILIES


def samples():
    rows = []
    for chain, family in matrix.targets()[0]:
        profile = (SOLANA_FAMILIES[family] + '-static' if family in SOLANA_FAMILIES
                   else sorted(PROFILE_FAMILIES[family])[0])
        for pool in range(2 if family == 'Uniswap V2' else 1):
            for kind, zero in matrix.QUOTE_DIRECTIONS:
                rows.append(dict(chainKey=chain, protocol=profile, case=profile, pool=str(pool),
                                 slot=10, height=12, quoteViewId='view', searchPolicyHash='policy',
                                 hash='block', kind=kind, direction='ZERO_FOR_ONE' if zero else 'ONE_FOR_ZERO',
                                 planHash=str(len(rows)), policyVersion='quote-search-policy/203',
                                 amount_in='17', amount_out='21', reference_amount_in='17', reference_amount_out='21'))
    return rows


class MatrixTest(unittest.TestCase):
    def test_count_extra_deployment_only_once(self):
        result = matrix.assemble(samples(), {}, [])
        self.assertTrue(result['passed'])
        self.assertEqual((result['checked_plans'], result['matched_cells']), (68, 64))
        self.assertEqual(sum(len(cell['plans']) == 2 for cell in result['cells']), 4)
        self.assertFalse(result['field_admission'])
        self.assertFalse(result['historical_original_bank_verified'])

    def test_do_not_splice_two_pools_or_snapshots(self):
        for field in ('pool', 'hash', 'quoteViewId', 'searchPolicyHash', 'height', 'slot'):
            rows = samples()
            if field == 'slot':
                next(r for r in rows if r['chainKey'].startswith('solana:'))[field] += 1
            else:
                rows[-1][field] = 13 if field == 'height' else 'other'
            result = matrix.assemble(rows, {}, [])
            self.assertFalse(result['passed'])
            self.assertEqual(len(result['missing']), 4)

    def test_reject_mixed_policy_and_duplicate_or_inconsistent_samples(self):
        rows = samples()
        rows[0]['policyVersion'] = 'quote-search-policy/202'
        self.assertFalse(matrix.assemble(rows, {}, [])['passed'])
        for field, replacement in [('planHash', '1'), ('direction', 'ONE_FOR_ZERO'),
                                   ('amount_in', '18'), ('reference_amount_out', '20'),
                                   ('chainKey', 'evm:0')]:
            rows = samples()
            rows[0][field] = replacement
            with self.subTest(field=field), self.assertRaises(ValueError):
                matrix.assemble(rows, {}, [])

    def test_failed_replay_records_gaps_without_promoting_the_other_source(self):
        evm = [r for r in samples() if r['chainKey'].startswith('evm:')]
        args = matrix.argparse.Namespace(evm_grid_dir=None, evm_reports=None, output=None,
                                         solana_bound=None, catalog=None, bank_directory=None)
        with patch.object(matrix, 'evm_plans', return_value=(evm, {})), \
                patch.object(matrix, 'solana_plans', side_effect=ValueError('bad evidence')):
            result = matrix.run(args)
        self.assertEqual(result['matched_cells'], 52)
        self.assertEqual(len(result['missing']), 12)
        self.assertEqual(result['errors'], ['solana: bad evidence'])
        self.assertFalse(result['passed'])

    def test_invalid_join_still_returns_a_failure_report(self):
        rows = samples()
        rows[-1]['planHash'] = rows[0]['planHash']
        args = matrix.argparse.Namespace(evm_grid_dir=None, evm_reports=None, output=None,
                                         solana_bound=None, catalog=None, bank_directory=None)
        with patch.object(matrix, 'evm_plans', return_value=(rows[:-1], {})), \
                patch.object(matrix, 'solana_plans', return_value=(rows[-1:], {})):
            result = matrix.run(args)
        self.assertFalse(result['passed'])
        self.assertEqual(len(result['missing']), 64)
        self.assertIn('duplicate plan', result['errors'][0])


if __name__ == '__main__':
    unittest.main()
