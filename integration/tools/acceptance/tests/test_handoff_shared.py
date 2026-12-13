"""Mutation checks against a recorded two-mode Geth shared DAG run."""
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.append(str(Path(__file__).resolve().parents[1]))


@unittest.skipUnless(os.environ.get('XONE_HANDOFF_DAG'), 'requires a shared Geth refresh archive')
class SharedHandoffTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import handoff_shared
        cls.mod = handoff_shared
        cls.root = Path(os.environ['XONE_HANDOFF_DAG'])
        cls.policy = 'quote-search-policy/207'

    def test_both_modes(self):
        result = self.mod.verify_shared(self.root, self.policy)
        self.assertEqual(set(result['modes']), {'exact-in', 'exact-out'})
        for mode in result['modes'].values():
            self.assertFalse(mode['ready'])
            self.assertEqual(mode['steps'], 5)
        with self.assertRaises(ValueError):
            self.mod.verify_shared(self.root, 'quote-search-policy/206')

    def test_missing_or_altered_archive(self):
        original = self.mod.read

        def altered(path):
            if path == self.root / filename:
                if change is None:
                    raise FileNotFoundError(filename)
                data, sha = original(path)
                change(data)
                return data, sha
            return original(path)

        def mutate_state(bank):
            bank['binding']['pools'][0]['reserve1'] = '100'

        for filename, change in [
            ('exact-in/verified-evidence.json', None),
            ('exact-out-bank/bank.json', mutate_state),
            ('headers.json', lambda x: x['source'].update(stateRoot='0x00')),
            ('exact-in/unified-verification.json', lambda x: x['rejections'].pop()),
            ('exact-out/verified-quote.json', lambda x: x['routes'].reverse()),
            ('exact-out/verified-evidence.json', lambda x: x['nodeSimulation'].update(gasUsed=1)),
        ]:
            with self.subTest(file=filename), patch.object(self.mod, 'read', altered), self.assertRaises(ValueError):
                self.mod.verify_shared(self.root, self.policy)

    def test_rehashed_build_and_simulation(self):
        original = self.mod.read
        digest = self.mod.digest
        for attack in ('transaction', 'reserves', 'authority', 'balance'):
            simulation, _ = original(self.root / 'exact-in/verified-simulation.json')
            build, _ = original(self.root / 'exact-in/verified-build.json')
            if attack == 'transaction':
                data = simulation['transaction']['data']
                simulation['transaction']['data'] = data[:-1] + '1'
                build['transaction'] = simulation['transaction']
                build['transactionCommitment'] = digest([build['transaction'], build['transactionContext']])
            elif attack == 'reserves':
                rows = simulation['outcome']['observations']
                next(r for r in rows if r['phase'] == 'pair_reserves_after')['output'] = '0x00'
            elif attack == 'authority':
                build['ready'] = True
            else:
                simulation['outcome']['balances']['recipient_buy_after'] = '1'
            build['simulationEvidenceHash'] = digest(simulation)
            build['buildHash'] = digest({k: v for k, v in build.items() if k != 'buildHash'})

            def changed(path):
                if path.name == 'verified-build.json':
                    return build, digest(build)
                if path.name == 'verified-simulation.json':
                    return simulation, digest(simulation)
                return original(path)

            with self.subTest(attack=attack), patch.object(self.mod, 'read', changed), self.assertRaises(ValueError):
                self.mod.verify_shared(self.root, self.policy)
