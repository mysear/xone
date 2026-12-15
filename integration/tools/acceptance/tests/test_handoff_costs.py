"""Exercise the local Geth comparison on captured FAST and VERIFIED plans."""
import json
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import handoff_costs as costs
from joint_quote_window import GRID_EDGE_POLICIES


@unittest.skipUnless(os.environ.get('XONE_HANDOFF_DAG_DIR'), 'requires a shared-geth-refresh dag')
class HandoffCosts(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = Path(os.environ['XONE_HANDOFF_DAG_DIR'])
        quote = json.loads((cls.directory / 'exact-in' / 'quote.json').read_bytes())
        cls.policy = quote['searchPolicyLimits']['policyVersion']

    def test_net_and_scope(self):
        result = costs.verify_costs(self.directory, self.policy)
        for mode, sign in [('exact-in', 1), ('exact-out', -1)]:
            for level in ('FAST', 'VERIFIED'):
                row = result[mode][level]
                self.assertEqual(row['allocationEvaluations'], 4)
                self.assertEqual(row['sharedSimulationAttempts'], 2)
                self.assertGreater(int(row['improvementAtoms']), 0)
                self.assertEqual(int(row['improvementAtoms']),
                                 sign * (int(row['objectiveAtoms']) - int(row['singleObjectiveAtoms'])))
        with self.assertRaises(ValueError):
            costs.verify_costs(self.directory, 'quote-search-policy/0')

    def reject(self, name, alter):
        read = costs.read

        def changed(path):
            value, sha = read(path)
            if path == self.directory / name:
                alter(value)
            return value, sha

        with patch.object(costs, 'read', changed), self.assertRaises(ValueError):
            costs.verify_costs(self.directory, self.policy)

    def test_incomplete_budgets(self):
        for field, replacement in [('simulationAttempts', 0), ('sharedSimulationAttempts', 0),
                                   ('maxSimulationPlans', 17), ('simulationBudgetExhausted', True)]:
            with self.subTest(field=field):
                self.reject('exact-in/quote.json',
                            lambda q: q['quality']['costRanking'].update({field: replacement}))
        self.reject('exact-out/verified-quote.json', lambda q: q['quality']['budgetReasons'].remove('VERIFICATION_LIMIT'))
        self.reject('exact-in/quote.json', lambda q: q['quality']['allocationSearch'].update(offGridPending=0))
        for name in ('exact-in/quote.json', 'exact-out/verified-quote.json'):
            for field, value in [('allocationLimitHit', False), ('selectedOutsideGrid', False),
                                 ('offGridEvaluations', 1), ('refinementDeadlineHit', True)]:
                with self.subTest(name=name, field=field):
                    self.reject(name, lambda q: q['quality']['allocationSearch'].update({field: value}))
            if self.policy in GRID_EDGE_POLICIES:
                self.reject(name, lambda q: q['quality']['allocationSearch'].pop('allocationLimitHit'))
        self.reject('exact-in/verified-quote.json',
                    lambda q: q['quality']['verifiedExecutionSearch'].update(comparableOrderedCandidates=2))

    def test_detached_or_underpriced_execution(self):
        self.reject('exact-in/alternative-1.json', lambda execution: execution.update(planHash='0' * 64))
        self.reject('exact-out/verified-simulation.json',
                    lambda execution: execution['outcome']['native_fees'].update(caller_after='1'))
        self.reject('exact-in/quote.json', lambda q: q['feeAdjustedAmount'].update(feeAtoms='0'))
        self.reject('exact-out/verified-quote.json',
                    lambda q: q['quality']['sharedSingleRouteComparison'].update(improvementAtoms='1'))
        self.reject('exact-in/verified-quote.json',
                    lambda q: q['quality']['costRanking']['sharedAlternativeComparisons'][0]['shared'].update(
                        objectiveAtoms='1'))

    def test_alternative_identity_and_order(self):
        def swap_steps(q):
            entry, = [r for r in q['quality']['sharedExecutionCandidates'] if r['flow'] == 'sharedDag']
            entry['candidate']['steps'].reverse()

        def alternative(q):
            row, = [r for r in q['quality']['costRanking']['sharedAlternativeComparisons']
                    if r['status'] == 'COMPARED']
            return row

        for name in ('exact-in/quote.json', 'exact-in/verified-quote.json'):
            with self.subTest(name=name):
                self.reject(name, swap_steps)
                self.reject(name, lambda q: alternative(q).update(candidateHash='1' * 64))
                self.reject(name, lambda q: alternative(q).update(sharedBasisPlanHash='2' * 64))
                self.reject(name, lambda q: alternative(q)['shared'].update(executionEvidenceHash='3' * 64))
        self.reject('exact-in/verified-alternative-1.json',
                    lambda execution: execution['outcome']['native_fees'].update(caller_after='1'))
        self.reject('exact-in/verified-alternative-1.json',
                    lambda execution: execution['nodeSimulation'].update(sourceStateRoot='0' * 64))


if __name__ == '__main__':
    unittest.main()
