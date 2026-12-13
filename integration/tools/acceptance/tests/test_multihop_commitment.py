"""Use a captured Ethereum grid and a separate two-pair VM run."""
from copy import deepcopy
import os
from pathlib import Path
import sys
import unittest

sys.path.append(str(Path(__file__).resolve().parents[1]))
from grid_parity import read
from multihop_commitment import BASE_CHECKS, LEGACY_HELPER, verify
from test_grid_commitment import rehash


@unittest.skipUnless(os.environ.get('XONE_GRID_CASE_DIR'), 'requires captured Ethereum two-hop grid')
class MultihopCommitmentTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(os.environ['XONE_GRID_CASE_DIR'])
        cls.grid, cls.sha = read(root / 'fixed_eth_multihop_grid.json')
        cls.vm, _ = read(root / 'multihop-vm.json')

    def test_complete_grid(self):
        self.assertEqual(verify(self.grid, self.sha, self.vm, require_protection=True), 10)
        with self.assertRaisesRegex(ValueError, 'VM source'):
            verify(self.grid, '0' * 64, self.vm)
        grid, vm = self.grid.copy(), self.vm.copy()
        del grid['protection_rows']
        with self.assertRaisesRegex(ValueError, 'six protection'):
            verify(grid, self.sha, vm)
        del vm['protection_rows']
        vm['negative_checks'] = BASE_CHECKS
        self.assertEqual(verify(grid, self.sha, vm), 4)
        with self.assertRaisesRegex(ValueError, 'six protection'):
            verify(grid, self.sha, vm, require_protection=True)

    def test_helper_and_negative_checks(self):
        checks = self.vm['negative_checks']
        for patch in (dict(helper_source_sha256=LEGACY_HELPER), dict(helper_source_sha256='0' * 64),
                      dict(negative_checks=checks[:-1]), dict(negative_checks=checks[:-1] + [checks[0]]),
                      dict(negative_checks=[])):
            with self.subTest(patch=patch), self.assertRaisesRegex(ValueError, 'VM helper'):
                verify(self.grid, self.sha, dict(self.vm, **patch))

    def test_rehashed_quote(self):
        for index in (0, 1, 5):
            for field in ('caller', 'recipient', 'view', 'settlement', 'pool', 'policy', 'plan'):
                with self.subTest(index=index, field=field):
                    grid = deepcopy(self.grid)
                    row = grid['protection_rows'][index]
                    q = row['response']
                    binding = q['executionBinding']
                    if field in ('caller', 'recipient'):
                        binding[field] = '0x' + '3' * 40
                    elif field == 'view':
                        # Self-consistent binding and quote, foreign protocol view.
                        key, = q['protocolViewIds']
                        q['protocolViewIds'][key] = 'a' * 64
                        for step in binding['steps']:
                            step['protocolViewId'] = 'a' * 64
                    elif field == 'settlement':
                        settlement = q['routeSettlements'][0]
                        if index == 0:
                            settlement['amounts'][1] = '1'
                        else:
                            settlement['hops'][0]['nextHopInput'] = '1'
                    elif field == 'pool':
                        binding['touchedPoolIds'].reverse()
                    elif field == 'policy':
                        q['searchPolicyLimits']['maxHops'] = 1
                    else:
                        row['execution_plan']['min_buy_amount'] = '1'
                    rehash(q)
                    with self.assertRaises(ValueError):
                        verify(grid, self.sha, self.vm)

    def test_budget_and_balance(self):
        for field in ('input_budget', 'caller_spent', 'caller_unspent', 'max_sell_amount',
                      'min_buy_amount', 'bridge_delta', 'recipient_delta', 'boundary_amounts',
                      'protection_rejected', 'reserves_and_timestamps', 'rejected'):
            with self.subTest(field=field):
                vm = deepcopy(self.vm)
                vm['protection_rows'][4][field] = '0'
                with self.assertRaisesRegex(ValueError, 'VM protection'):
                    verify(self.grid, self.sha, vm)
        grid = deepcopy(self.grid)
        grid['protection_rows'][5]['response']['unusedInputBudget'] = '0'
        with self.assertRaisesRegex(ValueError, 'ExactOut budget'):
            verify(grid, self.sha, self.vm)

    def test_duplicated_unclipped_case_with_matching_vm(self):
        grid, vm = deepcopy(self.grid), deepcopy(self.vm)
        grid['protection_rows'][2] = grid['protection_rows'][1]
        vm['protection_rows'][2] = dict(vm['protection_rows'][1], index=2)
        with self.assertRaisesRegex(ValueError, 'protection case'):
            verify(grid, self.sha, vm)
