import os
from copy import deepcopy
from itertools import combinations
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from v3_execution_handoff import ARB, OP, PORTABLE, check_row, load, verify


class PolicyTest(unittest.TestCase):
    def test_rejects_mixed_policy_archive(self):
        for versions in combinations((207, 208, 209, 210, 211, 212, 213), 2):
            rows = [(PORTABLE, dict(quote=dict(searchPolicyLimits=dict(policyVersion=f'quote-search-policy/{v}'))))
                    for v in versions]
            with self.subTest(versions=versions), self.assertRaisesRegex(ValueError, 'mixed V3 search policies'):
                verify(rows)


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

    def test_ancestry(self):
        for scope, original in self.rows:
            ethereum = scope == PORTABLE and original['chain'] == 'evm:1'
            for name in ('success', 'reverted'):
                for value in ([None, dict(source='RPC', links=1), dict(source='RPC', links=False),
                               dict(source='TRUSTED', links=0)] if ethereum else [dict(source='RPC', links=0)]):
                    row = deepcopy(original)
                    if value is None:
                        del row[name]['ancestry']
                    else:
                        row[name]['ancestry'] = value
                    with self.assertRaises(ValueError):
                        check_row(scope, row)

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

    def test_proven_allowance(self):
        samples = {s['transactionHash']: s for s in self.report['samples'] if 'allowanceBefore' in s}
        self.assertEqual(len(samples), 4)
        for scope, original in self.rows:
            if scope != PORTABLE or original['chain'] != 'evm:1':
                row = deepcopy(original)
                row['success']['allowanceBefore'] = '0'
                with self.assertRaises(ValueError):
                    check_row(scope, row)
                continue
            sample = samples[original['transactionHash']]
            for failed, name in ((False, 'success'), (True, 'reverted')):
                row = deepcopy(original)
                branch = next(b for b in row['branches'] if b['failed'] == failed)
                for key, side in (('allowanceBefore', 'before'), ('allowanceAfter', 'after')):
                    expected = branch[side][2]
                    sample_key = 'revertAllowance' + side.capitalize() if failed else key
                    self.assertEqual(sample[sample_key], expected)
                    del row[name][key]
                    with self.assertRaises(ValueError):
                        check_row(scope, row)
                    row[name][key] = str(int(expected) + 1)
                    with self.assertRaises(ValueError):
                        check_row(scope, row)
                    row[name][key] = expected
                # Identical offsets in both reports preserve every delta.
                for key, side in (('allowanceBefore', 'before'), ('allowanceAfter', 'after')):
                    row[name][key] = branch[side][2] = str(int(branch[side][2]) + 1)
                with self.assertRaises(ValueError):
                    check_row(scope, row)

    def test_replay_identity(self):
        replayed = [s for s in self.report['samples'] if s.get('canonicalReceiptReplay')]
        self.assertEqual(len(replayed), 4)
        for scope, original in self.rows:
            for failed, name in ((False, 'success'), (True, 'reverted')):
                row = deepcopy(original)
                result = row[name]
                if not (scope == PORTABLE and row['chain'] == 'evm:1' and failed):
                    result['canonicalReceiptReplay'] = True
                    with self.assertRaises(ValueError):
                        check_row(scope, row)
                    continue
                branch = next(b for b in row['branches'] if b['failed'])
                sample = next(s for s in replayed if s['transactionHash'] == row['transactionHash'])
                self.assertEqual(sample['ganacheBlockHash'], branch['blockHash'])
                self.assertEqual(sample['replayBlockHash'], result['blockHash'])
                self.assertNotEqual(branch['blockHash'], result['blockHash'])
                for item, key, value in (
                    (branch, 'canonicalReceiptReplay', False), (result, 'canonicalReceiptReplay', 1),
                    (branch, 'blockHash', result['blockHash']), (branch, 'replayBlockHash', branch['blockHash']),
                    (result, 'ganacheBlockHash', result['blockHash']),
                ):
                    previous = item[key]
                    item[key] = value
                    with self.assertRaises(ValueError):
                        check_row(scope, row)
                    item[key] = previous
                branch['blockHash'] = result['ganacheBlockHash'] = result['blockHash']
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
