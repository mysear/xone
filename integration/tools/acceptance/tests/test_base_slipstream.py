"""Single-pool replay images must carry the runtime and every touched storage slot."""
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from base_execution import export_image
from base_slipstream import pool_delta


@unittest.skipUnless(os.environ.get('XONE_BASE_SLIPSTREAM_SIGNED_IMAGE'), 'requires Slipstream replay image')
class SlipstreamImage(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.source = json.loads(Path(os.environ['XONE_BASE_SLIPSTREAM_SIGNED_IMAGE']).read_text())

    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / 'image.json'
        self.image = deepcopy(self.source)
        self.job = self.image.pop('job')
        self.reference = self.image.pop('ganache')
        self.grid = self.image.pop('grid_sha256')

    def export(self):
        export_image(self.path, self.grid, self.job, self.image, self.reference)

    def test_round_trip_and_no_overwrite(self):
        self.assertIs(self.job['slipstreamOnly'], True)
        self.assertEqual(self.job['pools'], ['0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59'])
        self.assertEqual(len(self.job['calls']), 16)
        self.assertEqual(self.reference['grid_sha256'], self.grid)
        self.export()
        self.assertEqual(json.loads(self.path.read_text()), self.source)
        self.path.write_bytes(b'keep')
        with self.assertRaises(FileExistsError):
            self.export()
        self.assertEqual(self.path.read_bytes(), b'keep')

    def test_missing_prestate(self):
        row = self.reference['rows'][0]
        for access, operation in [('storage_reads', 'SLOAD'), ('storage_writes', 'SSTORE')]:
            with self.subTest(access=access):
                slot = row[access][0]
                address, key = slot.split(':')
                account = next(a for a in self.job['accounts'] if a['address'].lower() == address)
                storage, reads = account['storage'], row['storage_reads']
                account['storage'] = [p for p in storage if int(p[0], 16) != int(key, 16)]
                self.assertLess(len(account['storage']), len(storage))
                if operation == 'SSTORE':
                    # Exercise a first write with no preceding read of the missing slot.
                    row['storage_reads'] = [s for s in reads if s != slot]
                with self.assertRaisesRegex(ValueError, 'Unproven Base ' + operation):
                    self.export()
                self.assertFalse(self.path.exists())
                account['storage'], row['storage_reads'] = storage, reads

    def test_changed_runtime(self):
        pool = next(a for a in self.job['accounts'] if a['address'].lower() == self.job['pools'][0])
        for obj, field in [(pool, 'code'), (self.image, 'executor_runtime'), (self.image, 'ledger_runtime')]:
            with self.subTest(field=field):
                original = obj[field]
                obj[field] += '00'
                with self.assertRaisesRegex(ValueError, 'Base runtime commitment mismatch'):
                    self.export()
                self.assertFalse(self.path.exists())
                obj[field] = original

    def test_pool_storage_delta(self):
        pool, = self.job['pools']
        account, = (a for a in self.job['accounts'] if a['address'].lower() == pool)
        before = {f'{pool}:0x{int(k, 16):064x}': str(int(v, 16)) for k, v in account['storage']}
        for row in self.reference['rows']:
            writes = row['storage_writes']
            delta = row['pool_storage_delta']
            final = {key: before[key] for key in writes}
            final.update({key: pair[1] for key, pair in delta.items()})
            self.assertEqual(pool_delta(before, writes, final), delta)
        key = writes[0]
        with self.assertRaisesRegex(ValueError, 'empty pool delta'):
            pool_delta(before, writes, {k: before[k] for k in writes})
        for changed in [writes[:-1], writes + [key]]:
            with self.assertRaisesRegex(ValueError, 'inconsistent pool writes'):
                pool_delta(before, changed, final)
        with self.assertRaisesRegex(ValueError, 'unproven'):
            pool_delta({k: v for k, v in before.items() if k != key}, writes, final)
        for value in ['-1', '01', str(2**256), 1]:
            with self.assertRaisesRegex(ValueError, 'invalid slot value'):
                pool_delta(before, writes, {**final, key: value})


if __name__ == '__main__':
    unittest.main()
