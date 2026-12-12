"""Independent prefix checks used before the local SBF runtime executes swaps."""
import importlib.util
from pathlib import Path
import struct
from types import SimpleNamespace
import unittest


ROOT = Path(__file__).resolve().parents[4]
SPEC = importlib.util.spec_from_file_location(
    'priority_worker', ROOT / 'dex-router/crates/simulation/workers/solana_sbf.py')
worker = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(worker)


def instruction(data, program=0, accounts=b''):
    return SimpleNamespace(program_id_index=program, accounts=accounts, data=data)


class PriorityPrefixTests(unittest.TestCase):
    def setUp(self):
        self.keys = [worker.COMPUTE_BUDGET, worker.RAYDIUM]
        self.swap = instruction(b'swap', program=1)
        self.limit = instruction(struct.pack('<BI', 2, 400_000))
        self.price = instruction(struct.pack('<BQ', 3, 7))
        self.fields = dict(computeUnitLimit=400_000, computeUnitPriceMicroLamports='7',
                           priorityFeeLamports='3', feeLamports='5003')

    def check(self, prefix, fields, *, cap=1_400_000, claim=False):
        return worker.swap_budget_prefix(fields, prefix + [self.swap], self.keys,
                                         {worker.RAYDIUM}, 2, cap, claim=claim)

    def test_classic_and_concentrated_limits(self):
        self.assertEqual(self.check([], {}), 0)
        self.assertEqual(self.check([self.limit, self.price], self.fields), 2)
        for target in (worker.ORCA, worker.RAYCLMM):
            legacy = dict(computeUnitLimit=1_400_000)
            priced = dict(legacy, computeUnitPriceMicroLamports='7', priorityFeeLamports='10',
                          feeLamports='5010')
            limit = instruction(struct.pack('<BI', 2, 1_400_000))
            for programs in ({target}, {worker.RAYDIUM, target}):
                keys = [worker.COMPUTE_BUDGET, target]
                legs = len(programs)
                self.assertEqual(worker.swap_budget_prefix(legacy, [limit, self.swap], keys,
                                                           programs, legs, 1_400_000), 1)
                self.assertEqual(worker.swap_budget_prefix(priced, [limit, self.price, self.swap],
                                                           keys, programs, legs, 1_400_000), 2)

    def test_unbound_or_misplaced_budget_is_rejected(self):
        prefix = [self.limit, self.price]
        for changed in (prefix[::-1], prefix * 2, prefix[1:], prefix[:1],
                        [self.swap, *prefix], [self.limit, self.swap, self.price],
                        [instruction(self.limit.data, accounts=b'x'), self.price],
                        [self.limit, instruction(self.price.data, accounts=b'x')],
                        [self.limit, instruction(self.price.data + b'x')],
                        [self.limit, instruction(struct.pack('<BQ', 3, 8))],
                        [instruction(struct.pack('<BI', 2, 200_000)), self.price]):
            with self.subTest(prefix=changed), self.assertRaises(ValueError):
                self.check(changed, self.fields)
        for patch in (dict(computeUnitLimit=400_000.0), dict(priorityFeeLamports='2'),
                      dict(feeLamports='2'), dict(computeUnitPriceMicroLamports='07'),
                      dict(computeUnitPriceMicroLamports=7)):
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                self.check(prefix, dict(self.fields, **patch))
        with self.assertRaises(ValueError):
            self.check(prefix, {})
        with self.assertRaises(ValueError):
            self.check(prefix, self.fields, cap=399_999)
        with self.assertRaises(ValueError):
            self.check(prefix, self.fields, claim=True)
