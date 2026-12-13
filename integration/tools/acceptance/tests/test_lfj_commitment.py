"""Rehashed mutations of the archived LFJ HTTP builds."""
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from grid_commitment import _hash, verify_grid_commitment
from lfj_commitment import verify_lfj
from test_grid_commitment import rehash


@unittest.skipUnless(os.getenv('XONE_LFJ_GRID') and os.getenv('XONE_GRID_REPORTS'), 'requires LFJ grid and reports')
class LfjCommitment(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.grid = json.loads(Path(os.environ['XONE_LFJ_GRID']).read_bytes())
        cls.directory = os.environ['XONE_GRID_REPORTS']
        verify_lfj(cls.grid, cls.directory)

    def test_surplus_only_in_lfj_harness(self):
        for row in self.grid['rows'][:-1]:
            verify_grid_commitment(row['request'], row['response'], row['execution_plan'])
        last = self.grid['rows'][-1]
        with self.assertRaisesRegex(ValueError, 'unexpected output surplus'):
            verify_grid_commitment(last['request'], last['response'], last['execution_plan'])

    def test_rehashed_pool_and_request_substitutions(self):
        for field in ['pool', 'snapshot', 'request']:
            grid = deepcopy(self.grid)
            row = grid['rows'][0]
            build = row['build']
            binding = build['binding']
            pool, = grid['snapshot']['pools']
            if field == 'snapshot':
                pool['lfj']['raw_reserve0'] = '1'
            if field == 'request':
                row['request']['slippageBps'] = 49
            else:
                binding['pool_state_hashes'][pool['pool_id']] = '0'*64 if field == 'pool' else _hash(pool)
                build['bindingHash'] = binding['binding_hash'] = _hash(['lfj-single/1', dict(binding, binding_hash='')])
            with self.assertRaisesRegex(ValueError, 'LFJ ' + field):
                verify_lfj(grid, self.directory)

    def test_rehashed_plan_context(self):
        for index in (0, 5):
            grid = deepcopy(self.grid)
            row = grid['rows'][index]
            plan, q, build = row['execution_plan'], row['response'], row['build']
            plan['context']['recipient'] = plan['context']['caller']
            del plan['plan_hash']
            plan['plan_hash'] = q['planHash'] = q['executionBinding']['planHash'] = _hash(plan)
            rehash(q)
            for k in ['planHash', 'executionBindingHash', 'quoteId', 'routeSettlementHash']:
                build[k] = q.get(k)
            binding = build['binding']
            binding['plan_hash'] = q['planHash']
            build['bindingHash'] = binding['binding_hash'] = _hash(['lfj-single/1', dict(binding, binding_hash='')])
            with self.assertRaisesRegex(ValueError, 'plan hash'):
                verify_lfj(grid, self.directory)


if __name__ == '__main__':
    unittest.main()
