"""Mutation checks against a recorded two-mode Geth shared DAG run."""
from copy import deepcopy
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from threading import local
import unittest
from unittest.mock import patch

sys.path.append(str(Path(__file__).resolve().parents[1]))


class DagAllocationTest(unittest.TestCase):
    def test_quote_only_endpoints(self):
        from ordered_split_http import check_quote_path
        for prefix in ('', 'xo-'):
            quote = prefix + 'a' * 64
            check_quote_path(f'/v1/quotes/{quote}/simulate')
            check_quote_path(f'/internal/quotes/{quote}/evidence')
            for action in ('build', 'prepare', 'submit', 'simulate/../build'):
                with self.subTest(action=action), self.assertRaises(RuntimeError):
                    check_quote_path(f'/v1/quotes/{quote}/{action}')

    def test_burst_latency_includes_request_clock_sample(self):
        import ordered_split_http as collector

        worker = local()

        def monotonic():
            worker.tick = getattr(worker, 'tick', 0) + 1
            return worker.tick

        def wall_time():
            self.assertEqual(worker.tick, 1)
            worker.sampled = True
            return 100_000_000

        def post(path, body, client):
            self.assertTrue(worker.sampled)
            return 200, {}

        with TemporaryDirectory() as tmp, patch.object(collector, 'time') as clock, \
                patch.object(collector, 'check_cached_quote'):
            clock.monotonic_ns.side_effect = monotonic
            clock.time_ns.side_effect = wall_time
            burst = collector.verified_burst(post, {}, {}, 'quote', {}, Path(tmp))
        self.assertEqual(burst['overlapNs'], 1)
        self.assertEqual([row['requestedAtMs'] for row in burst['samples']], [100] * 4)

    def test_exhaustive_grid_with_pending_off_grid_plans(self):
        from handoff_shared import verify_dag_allocation
        limits = dict(policyVersion='quote-search-policy/207', maxAllocationEvaluations=4, splitParts=2)
        search = dict(evaluations=4, maxEvaluations=4, gridPlanCountLowerBound=4, gridParts=2,
                      gridPlanCountExact=True, exhaustiveWithinGrid=True, singleRouteEvaluations=2,
                      gridRefinementEvaluations=2, offGridPending=2, unattemptedSingleRoutes=0,
                      refinementDeadlineHit=False, budgetExhausted=True)
        quality = dict(allocationSearch=search, budgetExhausted=True, budgetReasons=['ALLOCATION_LIMIT'])
        quote = dict(quality=quality, searchPolicyLimits=limits)
        verify_dag_allocation(quote)
        for version in range(208, 220):
            limits['policyVersion'] = f'quote-search-policy/{version}'
            with self.subTest(version=version), self.assertRaisesRegex(ValueError, 'DAG allocation limit'):
                verify_dag_allocation(quote)
        search['allocationLimitHit'] = True
        verify_dag_allocation(quote)
        for field, value in [('allocationLimitHit', False), ('selectedOutsideGrid', False),
                             ('offGridEvaluations', 1), ('refinementDeadlineHit', True)]:
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, 'DAG allocation'):
                quality['allocationSearch'] = dict(search, **{field: value})
                verify_dag_allocation(quote)


@unittest.skipUnless(os.environ.get('XONE_HANDOFF_DAG'), 'requires a shared Geth refresh archive')
class SharedHandoffTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import handoff_shared
        from quote_handoff import POLICIES
        cls.mod = handoff_shared
        cls.root = Path(os.environ['XONE_HANDOFF_DAG'])
        quote, _ = handoff_shared.read(cls.root / 'exact-in' / 'verified-quote.json')
        cls.policy = quote['searchPolicyLimits']['policyVersion']
        cls.others = [version for version in POLICIES if version != cls.policy]
        cls.quote_only = os.environ.get('XONE_HANDOFF_QUOTE_ONLY') == '1'

    def test_both_modes(self):
        result = self.mod.verify_shared(self.root, self.policy, quote_only=self.quote_only)
        self.assertIs(result.get('quote_only', False), self.quote_only)
        with self.assertRaises(ValueError):
            self.mod.verify_shared(self.root, self.policy, quote_only=not self.quote_only)
        self.assertEqual(set(result['modes']), {'exact-in', 'exact-out'})
        for label in result['modes']:
            for name in ('legacy', 'cached', 'burst'):
                filename = f'{label}/verified-{name}.json'
                self.assertEqual(filename in result['files'], (self.root / filename).is_file())
        for mode in result['modes'].values():
            self.assertEqual('buildHash' in mode, not self.quote_only)
            self.assertFalse(mode['ready'])
            self.assertEqual(mode['steps'], 5)
        for version in self.others:
            with self.subTest(version=version), self.assertRaises(ValueError):
                self.mod.verify_shared(self.root, version, quote_only=self.quote_only)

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
            ('exact-out/verified-legacy.json', None),
            ('exact-in/verified-cached.json', None),
            ('exact-in/unified-verification.json', lambda x: x.update(legacyEndpoint='/v1/quote-exact-out')),
            ('exact-in/verified-evidence.json', None),
            ('exact-out-bank/bank.json', mutate_state),
            ('headers.json', lambda x: x['source'].update(stateRoot='0x00')),
            ('exact-in/unified-verification.json', lambda x: x['rejections'].pop()),
            ('exact-out/verified-quote.json', lambda x: x['routes'].reverse()),
            ('exact-out/verified-evidence.json', lambda x: x['nodeSimulation'].update(gasUsed=1)),
        ]:
            with self.subTest(file=filename), patch.object(self.mod, 'read', altered), self.assertRaises(ValueError):
                self.mod.verify_shared(self.root, self.policy, quote_only=self.quote_only)

    def test_cache_and_optional_burst(self):
        for mode, endpoint in [('exact-in', '/v1/quote'), ('exact-out', '/v1/quote-exact-out')]:
            def read(name):
                return self.mod.read(self.root / mode / (name + '.json'))[0]

            quote = read('verified-quote')
            audit = read('unified-verification')
            audit.pop('verifiedBurst', None)
            legacy, cached = read('verified-legacy'), read('verified-cached')
            timestamp = quote['snapshotRef']['block']['timestamp_ms']
            requested = timestamp + cached['stateAgeMs']
            files = {mode + '/verified-legacy.json': legacy, mode + '/verified-cached.json': cached}

            def load(name):
                if name not in files:
                    raise FileNotFoundError(name)
                return files[name]

            check = self.mod._check_cache
            check(load, mode, audit, quote, endpoint)
            for name, pin in [('legacy', 'legacyHash'), ('cached', 'cachedHash')]:
                key = f'{mode}/verified-{name}.json'
                bad = dict(files[key], grossBuyAmount='0')
                with self.subTest(mode=mode, file=name), patch.dict(files, {key: bad}), self.assertRaises(ValueError):
                    check(load, mode, audit | {pin: self.mod.digest(bad)}, quote, endpoint)

            # Construct a control burst even for an old archive without that option.
            key = mode + '/verified-burst.json'
            files[key] = [deepcopy(cached) for _ in range(4)]
            with self.assertRaisesRegex(ValueError, 'undeclared'):
                check(load, mode, audit, quote, endpoint)
            audit['verifiedBurst'] = dict(overlapNs=10, samples=[
                dict(path=path, quoteHash=self.mod.digest(cached), status=200, requestedAtMs=requested,
                     startNs=1, endNs=11, latencyNs=10) for path in ['/v1/quotes', endpoint] * 2])
            check(load, mode, audit, quote, endpoint)
            for attack in ('amount', 'expiry', 'overlap', 'latency', 'endpoint', 'response_time', 'missing'):
                changed = deepcopy(audit)
                sample = changed['verifiedBurst']['samples'][0]
                with self.subTest(mode=mode, attack=attack), patch.dict(files, {key: deepcopy(files[key])}):
                    reply = files[key][0]
                    if attack == 'amount':
                        reply['grossBuyAmount'] = '0'
                    elif attack == 'expiry':
                        sample['requestedAtMs'] = quote['validity']['expiresAtMs']
                        reply['stateAgeMs'] = sample['requestedAtMs'] - timestamp
                    elif attack == 'overlap':
                        sample.update(startNs=11, endNs=21)
                    elif attack == 'latency':
                        sample['latencyNs'] += 1
                    elif attack == 'endpoint':
                        sample['path'] = endpoint
                    elif attack == 'response_time':
                        reply['stateAgeMs'] += 2
                    else:
                        del files[key]
                    sample['quoteHash'] = self.mod.digest(reply)
                    with self.assertRaises(ValueError):
                        check(load, mode, changed, quote, endpoint)

    def test_rehashed_build_and_simulation(self):
        original = self.mod.read
        digest = self.mod.digest
        if self.quote_only:
            for attack in ('build', 'scope', 'simulation', 'balance'):
                audit, _ = original(self.root / 'exact-in/unified-verification.json')
                simulation, _ = original(self.root / 'exact-in/verified-simulation.json')
                if attack == 'build':
                    audit['requestPaths'].append('/v1/quotes/' + audit['quoteId'] + '/build')
                elif attack == 'scope':
                    del audit['quoteOnly']
                elif attack == 'simulation':
                    simulation['planHash'] = 'f' * 64
                else:
                    simulation['outcome']['balances']['recipient_buy_after'] = '1'
                audit['simulationHash'] = digest(simulation)

                def altered(path):
                    if path == self.root / 'exact-in/unified-verification.json':
                        return audit, digest(audit)
                    if path == self.root / 'exact-in/verified-simulation.json':
                        return simulation, digest(simulation)
                    return original(path)

                with self.subTest(attack=attack), patch.object(self.mod, 'read', altered), self.assertRaises(ValueError):
                    self.mod.verify_shared(self.root, self.policy, quote_only=True)
            return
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
