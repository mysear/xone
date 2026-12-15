"""Exercise both amount modes and directions on the addressed Base archive."""
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sys.path.insert(0, str(Path(__file__).resolve().parent))
from base_split_commitment import _outside_grid, verify_base_commitment
from grid_base_split import bind_grid
from joint_quote_window import GRID_EDGE_POLICIES
from quote_handoff import check_budget
from test_grid_commitment import rehash


class GridBoundaryTest(unittest.TestCase):
    def test_cumulative_floor_checks_every_ordered_boundary(self):
        # floor(10 * i / 4) gives 2, 5, 7, 10. The middle leg of 3 is valid.
        self.assertFalse(_outside_grid(10, 4, [2, 3, 2, 3]))
        self.assertTrue(_outside_grid(10, 4, [2, 2, 3, 3]))
        self.assertTrue(_outside_grid(10, 4, [3, 2, 2, 3]))
        with self.assertRaisesRegex(ValueError, 'allocation total'):
            _outside_grid(10, 4, [2, 3, 2])


@unittest.skipUnless(os.environ.get('XONE_BASE_GRID_OUTPUT'), 'requires Base archived split grid')
class BaseSplitCommitments(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.grid = json.loads(Path(os.environ['XONE_BASE_GRID_OUTPUT']).read_text())
        cls.rows = cls.grid['rows']

    def test_complete_and_unique(self):
        self.assertEqual(len(bind_grid(self.grid)), 4)
        reversed_grid = dict(rows=self.rows[::-1])
        self.assertEqual(len(bind_grid(reversed_grid)), 4)
        check_budget(reversed_grid, self.rows[0]['response']['searchPolicyLimits']['maxAllocationEvaluations'])
        for rows in (self.rows[:-1], self.rows[:-1] + [self.rows[0]]):
            with self.assertRaises(ValueError):
                bind_grid(dict(rows=rows))

    def test_limits_amounts_and_identity(self):
        for i, row in enumerate(self.rows):
            q = row['response']
            verify_base_commitment(row)
            out = row['request']['kind'] == 'EXACT_OUT'
            for section, field, value in (
                ('request', 'recipient', row['request']['caller']),
                ('request', 'maxSellAmount' if out else 'sellAmount', '1'),
                ('plan', 'min_buy_amount', '0'),
                ('response', 'unusedInputBudget' if out else 'refund', '1'),
                ('response', 'maxSellAmount' if out else 'minBuyAmount', '0'),
                ('response', 'requestHash', '0' * 64),
                ('response', 'searchPolicyHash', '0' * 64),
                ('response', 'quoteId', '0' * 64),
            ):
                with self.subTest(index=i, field=field):
                    bad = deepcopy(row)
                    self.assertNotEqual(bad[section][field], value)
                    bad[section][field] = value
                    with self.assertRaises(ValueError):
                        verify_base_commitment(bad)
            control = deepcopy(q)
            rehash(control)
            self.assertEqual(control, q)

    def test_allocation_budget_evidence(self):
        for index, row in enumerate(self.rows):
            cap = row['response']['searchPolicyLimits']['maxAllocationEvaluations']
            for field, value in (('maxEvaluations', 1000 if cap == 12 else 12),
                                 ('evaluations', cap + 1), ('budgetExhausted', cap != 12)):
                with self.subTest(index=index, field=field):
                    bad = deepcopy(row)
                    bad['response']['quality']['allocationSearch'][field] = value
                    with self.assertRaisesRegex(ValueError, 'Base allocation budget'):
                        verify_base_commitment(bad)
            bad = deepcopy(row)
            bad['response']['quality']['budgetReasons'] = [] if cap == 12 else ['ALLOCATION_LIMIT']
            with self.assertRaisesRegex(ValueError, 'Base allocation budget'):
                verify_base_commitment(bad)

    def test_selected_grid_and_limit_at_both_gates(self):
        for index, row in enumerate(self.rows):
            q = row['response']
            cap = q['searchPolicyLimits']['maxAllocationEvaluations']
            search = q['quality']['allocationSearch']
            mutations = [('selectedOutsideGrid', not search.get('selectedOutsideGrid')),
                         ('allocationLimitHit', cap != 12), ('refinementDeadlineHit', True),
                         ('gridParts', 1), ('gridPlanCountLowerBound', 1), ('offGridEvaluations', 0)]
            if q['searchPolicyLimits']['policyVersion'] in GRID_EDGE_POLICIES:
                mutations.append(('allocationLimitHit', None))
                mutations.extend([('offGridPending', 1234), ('offGridPending', 0)])
                if cap == 12:
                    pending = search['offGridPending']
                    mutations.extend([('offGridPending', None), ('offGridPending', float(pending)),
                                      ('offGridPending', 2 if pending == 3 else 3)])
            for field, value in mutations:
                with self.subTest(index=index, field=field, value=value):
                    bad = deepcopy(self.grid)
                    altered = bad['rows'][index]['response']['quality']['allocationSearch']
                    if value is None:
                        del altered[field]
                    else:
                        altered[field] = value
                    with self.assertRaises(ValueError):
                        bind_grid(bad)
                    with self.assertRaises(ValueError):
                        check_budget(bad, cap)

    def test_rehashed_execution_and_settlement(self):
        for index, row in enumerate(self.rows):
            for field in ('caller', 'expiresAtMs', 'costsHash', 'protocolViewId', 'routeIndex',
                          'steps', 'touchedPoolIds', 'allowedProtocols', 'settlement'):
                bad = deepcopy(row)
                quote = bad['response']
                binding = quote['executionBinding']
                with self.subTest(index=index, field=field):
                    if field == 'caller':
                        binding[field] = binding['recipient']
                    elif field == 'expiresAtMs':
                        binding[field] += 1
                    elif field == 'costsHash':
                        binding[field] = '0' * 64
                    elif field == 'protocolViewId':
                        step = binding['steps'][0]
                        key = step['protocol'] + '@' + step['adapterVersion']
                        quote['protocolViewIds'][key] = step[field] = '0' * 64
                    elif field == 'routeIndex':
                        binding['steps'][0][field] = False
                    elif field == 'settlement':
                        if 'routeSettlements' not in quote:
                            quote['routeSettlements'] = []
                        elif quote['kind'] == 'EXACT_OUT':
                            quote['routeSettlements'][0]['hops'][0]['amountDelivered'] = '0'
                        else:
                            quote['routeSettlements'][0]['amounts'][0] = '0'
                    elif len(binding[field]) > 1:
                        binding[field].reverse()
                    else:
                        binding[field].clear()
                    rehash(quote)
                    self.assertNotEqual(quote, row['response'])
                    with self.assertRaises(ValueError):
                        verify_base_commitment(bad)


if __name__ == '__main__':
    unittest.main()
