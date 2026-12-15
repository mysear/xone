"""Check local Bank estimates and addressed plans against pinned restart captures."""
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from captured_bank_parity import evaluate, verify_pair
from grid_parity import digest, read
from test_grid_commitment import rehash


@unittest.skipUnless(os.environ.get('XONE_CAPTURED_BANK_GRID_DIR') and os.environ.get('XONE_CAPTURED_BANK_REPORTS'),
                     'requires captured Bank grids, restart files and native references')
class CapturedBankParity(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = Path(os.environ['XONE_CAPTURED_BANK_REPORTS'])
        root = Path(os.environ['XONE_CAPTURED_BANK_GRID_DIR'])
        cls.estimates = root / 'captured_bank_grid.json'
        cls.plans = root / 'captured_bank_plan_grid.json'
        cls.snapshot_pin = digest((cls.directory / 'restarted-snapshot.json').read_bytes())
        cls.quotes_pin = digest((cls.directory / 'restarted-quotes.json').read_bytes())

    def check_grid(self, **changes):
        args = dict(directory=self.directory, snapshot_sha256=self.snapshot_pin,
                    quotes_sha256=self.quotes_pin, estimates=self.estimates, plans=self.plans)
        return evaluate(**(args | changes))

    def reject_grid(self, role, grid):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / getattr(self, role).name
            path.write_text(json.dumps(grid), encoding='utf-8')
            with self.assertRaises(ValueError):
                self.check_grid(**{role: path})

    def test_same_bank_native_parity(self):
        result = self.check_grid()
        self.assertIs(result['passed'], True)
        self.assertEqual(result['matched_cells'], 12)
        self.assertEqual(result['matched_hops'], 20)
        self.assertEqual(result['matched_plans'], 16)

    def test_same_slot_previous_router_amounts(self):
        snapshot, _ = read(self.directory / 'restarted-snapshot.json')
        estimates, _ = read(self.estimates)
        plans, _ = read(self.plans)
        checked = []
        for estimate, plan in zip(estimates['rows'], plans['rows'], strict=True):
            for row in (estimate, plan):
                row['request_source_ref'] = snapshot['reference']
                row['reference_kind'] = 'LOCALNET_PREVIOUS_ROUTER'
            previous = deepcopy(estimate['response'])
            original = dict(request=estimate['request'], response=previous, owner_snapshot=snapshot)
            kind = original['request']['kind']
            with self.subTest(kind=kind, sell=original['request']['sellToken']):
                verify_pair(original, estimate, plan, snapshot)
                field = 'requiredSellAmount' if kind == 'EXACT_OUT' else 'consumedIn'
                previous[field] = str(int(previous[field]) + 1)
                with self.assertRaisesRegex(ValueError, 'same-Bank amounts changed'):
                    verify_pair(original, estimate, plan, snapshot)
                checked.append(kind)
        self.assertCountEqual(checked, ['EXACT_IN', 'EXACT_OUT'] * 8)

    def test_estimates_reject_invented_net_amounts_and_reasons(self):
        estimates, _ = read(self.estimates)
        for kind, net in (('EXACT_IN', 'netBuyAmountEstimate'), ('EXACT_OUT', 'netSellAmountEstimate')):
            index = next(i for i, row in enumerate(estimates['rows']) if row['request']['kind'] == kind)
            for field in (net, 'feeAdjustedAmount', 'unavailableReason'):
                with self.subTest(kind=kind, field=field):
                    bad = deepcopy(estimates)
                    quote = bad['rows'][index]['response']
                    self.assertNotEqual(quote[field], '999999')
                    quote[field] = '999999'
                    self.reject_grid('estimates', bad)

    def test_archive_and_grid_pins(self):
        for key in ('snapshot_sha256', 'quotes_sha256'):
            with self.subTest(pin=key), self.assertRaises(ValueError):
                self.check_grid(**{key: '0' * 64})
            for role in ('estimates', 'plans'):
                with self.subTest(role=role, pin=key):
                    grid, _ = read(getattr(self, role))
                    grid[key] = '0' * 64
                    self.reject_grid(role, grid)

    def test_missing_duplicate_and_cross_slot_rows(self):
        for role in ('estimates', 'plans'):
            for mutation in ('missing', 'duplicate', 'source', 'response'):
                with self.subTest(role=role, mutation=mutation):
                    grid, _ = read(getattr(self, role))
                    rows = grid['rows']
                    if mutation == 'missing':
                        rows.pop()
                    elif mutation == 'duplicate':
                        rows[-1] = rows[0]
                    elif mutation == 'source':
                        rows[0]['request_source_ref']['block']['number_or_slot'] += 1
                    else:
                        rows[0]['response']['snapshotRef']['block']['number_or_slot'] += 1
                    self.reject_grid(role, grid)

    def test_two_hop_rehashed_binding_and_settlement(self):
        grid, _ = read(self.plans)
        checked = []
        for index, row in enumerate(grid['rows']):
            original = row['response']
            if len(original['executionBinding']['steps']) != 2:
                continue
            control = deepcopy(original)
            rehash(control)
            self.assertEqual(control, original)
            checked.append((original['kind'], row['request']['sellToken']))
            for field in ('steps', 'touchedPoolIds', 'allowedProtocols', 'routeSettlements'):
                with self.subTest(case=checked[-1], field=field):
                    bad = deepcopy(grid)
                    q = bad['rows'][index]['response']
                    if field == 'routeSettlements':
                        settlement = q[field][0]
                        if q['kind'] == 'EXACT_IN':
                            amounts = settlement['amounts']
                            amounts[1] = str(int(amounts[1]) + 1)
                        else:
                            settlement['hops'].reverse()
                    else:
                        q['executionBinding'][field].reverse()
                    rehash(q)
                    self.assertNotEqual(q['quoteId'], original['quoteId'])
                    self.reject_grid('plans', bad)
        tokens = {token for _, token in checked}
        self.assertEqual(len(tokens), 2)
        self.assertCountEqual(checked, [(kind, token) for kind in ('EXACT_IN', 'EXACT_OUT') for token in tokens])


if __name__ == '__main__':
    unittest.main()
