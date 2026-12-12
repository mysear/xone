import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import grid_parity as parity


class GridParityTest(unittest.TestCase):
    def test_exact_atoms_and_binding(self):
        case = dict(archive_id='pool', report_sha256='1' * 64,
                    amount_in=str(2**200), amount_out='100')
        row = dict(case, engine=parity.COMMANDS['lfj'][2],
                   proof=dict(runtime_sha256='2' * 64, archive_sha256='3' * 64))
        evidence = [('lfj', row)]
        parity.compare(case, 'lfj', evidence)
        self.assertEqual(case['delta_amount_in'], '0')
        for invalid in [[], evidence * 2, [('v2', row)]]:
            with self.assertRaises(ValueError):
                parity.compare(case, 'lfj', invalid)
        for key, value in [('amount_in', str(2**200 - 1)), ('amount_out', '0100'),
                           ('archive_id', 'other'), ('report_sha256', '4' * 64),
                           ('engine', 'other'), ('proof', dict(row['proof'], archive_sha256='0'))]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                parity.compare(case, 'lfj', [('lfj', dict(row, **{key: value}))])

    def test_no_combining_two_incomplete_pools(self):
        pool = dict(chain_key='evm:1', protocol='uniswap-v2')
        samples = {name: (name, '', pool) for name in ('a', 'b')}
        cases = [dict(archive_id=name, kind=kind, zero_for_one=zero, amount_out='1', target='1')
                 for kind, zero in parity.QUOTE_DIRECTIONS for name in ['a' if zero else 'b']]
        errors = []
        pools, families = parity.coverage(samples, cases, errors)
        self.assertEqual(len(errors), 4)
        self.assertEqual(pools, {'a': 2, 'b': 2})
        self.assertEqual(sum(families.values()), 2)

    def test_wrong_grid_or_invalid_index(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / 'v2.json'
            for sha, index in [('bad', 0), ('ok', True), ('ok', -1), ('ok', 56)]:
                errors = []
                path.write_text(json.dumps(dict(grid_sha256=sha, rows=[dict(index=index)])))
                self.assertFalse(parity.references({'v2': path}, 'ok', 56, {}, errors))
                self.assertTrue(errors)

    def test_existing_results_never_prove_execution(self):
        complete = ({str(i): 4 for i in range(14)}, {str(i): 4 for i in range(13)})
        grid = dict(rows=[{}] * 56, errors=[], source='FIXED_EVM_PARSER_ARCHIVE',
                    offline=True, production=False, freshness_claimed=False,
                    expected_requests=56, single_pool_cells=56, mixed_routes=0)
        with (patch.object(parity, 'archives'), patch.object(parity, 'read', return_value=(grid, 'sha')),
              patch.object(parity, 'references'), patch.object(parity, 'bind'),
              patch.object(parity, 'compare'), patch.object(parity, 'coverage', return_value=complete),
              patch.object(parity, 'run_engine') as run):
            result = parity.evaluate(None, None, None, ['v2', 'v3', 'lfj'])
        self.assertFalse(result['errors'])
        self.assertFalse(result['independent_amount_parity_verified'])
        run.assert_not_called()


if __name__ == '__main__':
    unittest.main()
