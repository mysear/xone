import os
from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from grid_parity import read
from v3_approval_handoff import verify, verify_row


@unittest.skipUnless(os.getenv('XONE_V3_APPROVAL_GRANTS'), 'requires local V3 grants')
class ApprovalHandoffTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        grants = Path(os.environ['XONE_V3_APPROVAL_GRANTS'])
        cls.directory = grants.parent
        cls.rows, _ = read(grants)
        verify(cls.rows, cls.directory)

    def test_coverage(self):
        for rows in (self.rows[:-1], self.rows[:-1] + self.rows[:1]):
            with self.assertRaises(ValueError):
                verify(rows, self.directory)

    def test_mixed_origins(self):
        for change in ('hash', 'height', 'nonce'):
            with self.subTest(change=change):
                rows = deepcopy(self.rows)
                row = rows[0]
                if change == 'hash':
                    other = '0x' + 'ab' * 32
                    row['anchor']['blockHash'] = row['grant']['parentHash'] = other
                    row['approval']['blockHash'] = row['approval']['quoteBlockHash'] = other
                elif change == 'height':
                    for section in ('anchor', 'approval', 'grant', 'swap'):
                        row[section]['blockNumber'] = str(int(row[section]['blockNumber']) + 1)
                    row['swap']['quoteBlockNumber'] = row['grant']['blockNumber']
                else:
                    for section in ('grant', 'swap'):
                        row[section]['nonce'] = str(int(row[section]['nonce']) + 1)
                verify_row(row)
                with self.assertRaises(ValueError):
                    verify(rows, self.directory)

    def test_cross_branch_reuse(self):
        for section in ('grant', 'swap'):
            for key in ('hash', 'blockHash'):
                with self.subTest(section=section, key=key):
                    rows = deepcopy(self.rows)
                    row = rows[0]
                    row[section][key] = rows[1][section][key]
                    if section == 'grant' and key == 'blockHash':
                        row['swap']['quoteBlockHash'] = row['swap']['parentHash'] = row['grant'][key]
                    verify_row(row)
                    with self.assertRaises(ValueError):
                        verify(rows, self.directory)

    def test_consistent_summary_disagrees_with_capture(self):
        for change in ('nonce', 'height', 'grant', 'swap'):
            with self.subTest(change=change):
                rows = deepcopy(self.rows)
                for row in rows:
                    if change == 'nonce':
                        for section in ('grant', 'swap'):
                            row[section]['nonce'] = str(int(row[section]['nonce']) + 1)
                    elif change == 'height':
                        for section in ('anchor', 'approval', 'grant', 'swap'):
                            row[section]['blockNumber'] = str(int(row[section]['blockNumber']) + 1)
                        row['swap']['quoteBlockNumber'] = row['grant']['blockNumber']
                    else:
                        item = row[change]
                        field = 'gasUsed' if change == 'grant' else 'effectiveGasPrice'
                        item[field] = str(int(item[field]) + 1)
                        item['feeWei'] = str(int(item['gasUsed']) * int(item['effectiveGasPrice']))
                    verify_row(row)
                with self.assertRaisesRegex(ValueError, 'captured'):
                    verify(rows, self.directory)

    def test_identity_and_settlement(self):
        for original in self.rows:
            anchor, grant = original['anchor'], original['grant']
            for section, key, value in (
                ('approval', 'owner', original['sellToken']),
                ('approval', 'amount', str(2**256 - 1)),
                ('approval', 'observedAllowance', '1'),
                ('approval', 'signed', True),
                ('approval', 'blockHash', grant['blockHash']),
                ('grant', 'parentHash', grant['blockHash']),
                ('grant', 'feeWei', '1'),
                ('grant', 'gasUsed', '0'),
                ('grant', 'status', 'REVERTED'),
                ('swap', 'parentHash', anchor['blockHash']),
                ('swap', 'blockNumber', grant['blockNumber']),
                ('swap', 'quoteId', anchor['quoteId']),
                ('swap', 'quoteBlockHash', anchor['blockHash']),
                ('swap', 'hash', grant['hash']),
                ('swap', 'nonce', grant['nonce']),
                ('swap', 'effectiveGasPrice', '0'),
                ('swap', 'feeWei', '1'),
                ('swap', 'spent', '0'),
                ('swap', 'received', '0'),
                ('swap', 'unusedInput', '999999'),
                ('swap', 'allowanceAfter', '999999'),
                ('swap', 'status', 'REVERTED'),
            ):
                with self.subTest(section=section, key=key, mode=original['mode']):
                    row = deepcopy(original)
                    row[section][key] = value
                    with self.assertRaises(ValueError):
                        verify_row(row)

    def test_scope_and_payload(self):
        for original in self.rows:
            for key, value in [('buildError', None), ('publicTransactionsSubmitted', True)]:
                with self.assertRaises(ValueError):
                    verify_row({**original, key: value})
            for section in ('approval', 'anchor', 'grant', 'swap'):
                row = deepcopy(original)
                row[section]['signedTransaction'] = 'forbidden'
                with self.assertRaises(ValueError):
                    verify_row(row)
            row = deepcopy(original)
            row['approval']['transaction']['data'] = '0x095ea7b3'
            with self.assertRaises(ValueError):
                verify_row(row)


if __name__ == '__main__':
    unittest.main()
