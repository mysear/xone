import os
from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from v3_execution_handoff import ARB, OP, check_row, load, verify


@unittest.skipUnless(os.getenv('XONE_V3_HANDOFF_DIRS'), 'requires local V3 HTTP reports')
class HandoffTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.rows = load(*map(Path, os.environ['XONE_V3_HANDOFF_DIRS'].split(os.pathsep)))
        cls.report = verify(cls.rows)

    def test_coverage(self):
        self.assertEqual(self.report['cells'], 24)
        self.assertEqual(len(self.report['samples']), 32)
        for rows in (self.rows[:-1], self.rows[:-1] + self.rows[:1]):
            with self.assertRaises(ValueError):
                verify(rows)

    def test_mutations(self):
        for scope, original in self.rows:
            for section, key, value in (
                ('quote', 'engineVersion', 'old'),
                ('quote', 'requestHash', 'old'),
                ('quote', 'quoteId', 'old'),
                ('quote', 'planHash', 'old'),
                ('quote', 'executionBindingHash', 'old'),
                ('build', 'buildHash', 'old'),
                ('build', 'bindingHash', 'old'),
                ('build', 'purpose' if scope == OP else 'simulatorVersion', 'old'),
                ('verified', 'signatureVerified', False),
                ('verified', 'transactionHash', '0x' + '1' * 64),
                ('verified', 'signedTransaction', 'forbidden'),
                ('success', 'spent', '0'),
                ('success', 'blockHash', ''),
                ('success', 'blockNumber', '-1'),
                ('reverted', 'transactionCount', 0),
                ('reverted', 'transactionIndex', '-1'),
                ('success', 'received', '0'),
                ('success', 'unusedInput', '999999'),
                ('success', 'feeWei', '1'),
                ('reverted', 'spent', '1'),
                ('reverted', 'received', '1'),
                ('reverted', 'feeWei', '1'),
            ):
                with self.subTest(scope=scope, section=section, key=key):
                    row = deepcopy(original)
                    row[section][key] = value
                    with self.assertRaises(ValueError):
                        check_row(scope, row)
            if scope != ARB:
                row = deepcopy(original)
                row['success']['checkpoint']['hash'] = '0x' + '1' * 64
                with self.assertRaises(ValueError):
                    check_row(scope, row)

    def test_arb_rpc(self):
        for scope, original in self.rows:
            if scope != ARB:
                continue
            row = deepcopy(original)
            row['verified']['transactionHash'] = row['success']['hash'] = row['reverted']['hash'] = '0x' + '2' * 64
            with self.assertRaises(ValueError):
                check_row(scope, row)
            for branch in ('success', 'reverted'):
                for key in ('transactionHash', 'blockHash', 'blockNumber', 'transactionIndex',
                            'status', 'gasUsed', 'effectiveGasPrice'):
                    with self.subTest(branch=branch, key=key):
                        row = deepcopy(original)
                        records = row['receipts'][branch]['records']
                        receipt = next(r['result'] for r in records if r['method'] == 'eth_getTransactionReceipt')
                        receipt[key] = '0xdead'
                        with self.assertRaises(ValueError):
                            check_row(scope, row)


if __name__ == '__main__':
    unittest.main()
