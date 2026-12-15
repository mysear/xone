"""Exercise both sides of each addressed single-pool quote's atomic slippage boundary."""
import base64
import json
import os
from pathlib import Path
import struct
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import r01_public_catalog_solana_process as process
from r01_public_catalog_solana_bank import run_native_accounts
from solana_bound_grid import check_bound_cell


@unittest.skipUnless(os.environ.get('XONE_SOLANA_BOUND_RESULTS'), 'requires run --quote-only --bound-grid')
class BoundLimitTests(unittest.TestCase):
    def test_original_program_atomic_limits(self):
        output = Path(os.environ['XONE_SOLANA_BOUND_RESULTS'])
        with process.archived_live_bank_inputs() as inputs:
            for label in process.DEFAULT_LABELS:
                fixture = process.FixedBankRPC(label, clmm_window='nearest-three', **inputs)
                record = json.loads((output / label / 'result.json').read_text())
                for out, key in ((False, 'address_free_quotes'), (True, 'address_free_exact_out_quotes')):
                    self.assertEqual(len(record[key]), 2)
                    for forward, row in zip((True, False), record[key], strict=True):
                        with self.subTest(protocol=label, exact_out=out, forward=forward):
                            self.check_boundary(fixture, row, out, forward)

    def check_boundary(self, fixture, row, out, forward):
        request = process.quote_grid_request(fixture.manifest['pool'], forward, out)
        estimate = process.recorded_http_body(row['response'])
        quote = process.recorded_http_body(row['bound']['response'])
        sold, bought = int(quote['consumedIn']), int(quote['grossBuyAmount'])
        errors = {'cpmm': (6005, 6005), 'clmm': (6018, 6019), 'orca': (6036, 6037)}
        # Start each probe from the same public accounts, Clock and program bytes.
        # The harness's first case tests an extreme limit. Inspect its second case.
        for tighter in (0, 1):
            maximum = sold - tighter if out else sold
            minimum = bought if out else bought + tighter
            native = run_native_accounts(
                fixture.manifest, fixture.accounts, fixture.binding, fixture.clock,
                amount=maximum, minimum_amount_out=minimum, a_to_b=forward,
                exact_out=bought if out else None)
            case = native['cases'][1]
            data = base64.b64decode(case['instruction_data_base64'], validate=True)
            expected = (minimum, maximum) if out and fixture.label != 'cpmm' else (maximum, minimum)
            self.assertEqual(struct.unpack_from('<QQ', data, 8), expected)
            if not tighter:
                self.assertTrue(case['success'])
                self.assertTrue(native['controlled_net_recipient_verified'])
                self.assertEqual(case['net_recipient_raw_delta'], bought)
                check_bound_cell(fixture, native, request, estimate, recorded=row['bound'])
            else:
                self.assertFalse(case['success'])
                self.assertEqual(case['native_result']['err'],
                                 {'InstructionError': [0, {'Custom': errors[fixture.label][out]}]})
                self.assertEqual(case['net_recipient_raw_delta'], 0)
                pool = fixture.manifest['pool']
                tracked = {pool['pool'], pool['vault_a'], pool['vault_b']}
                tracked.update(item['address'] for item in native['local_overrides'])
                self.assertEqual(set(case['before']), tracked)
                self.assertEqual(case['before'], case['after'])
