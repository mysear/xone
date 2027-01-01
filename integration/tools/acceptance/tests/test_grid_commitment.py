"""Exercise the offline checks on captured FAST plans and rehashed mutations."""
from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import unittest
from unittest import mock

sys.path.append(str(Path(__file__).resolve().parents[1]))
import bank_grid_parity as bank
from enriched_grid_test import canonical, verify
import grid_commitment
from grid_commitment import FixedReplayPolicy, verify_search_policy
from grid_parity import digest, read
from joint_quote_window import (BOUNDED_SEARCH_LIMITS, SUPPLEMENT_LIMITS, SUPPLEMENT_POLICY,
                                BRANCH_LIMITS_BY_POLICY, BRANCH_TRIPLE_LIMITS, PAIR_RESERVE_LIMITS, REQUEST_BUDGET_LIMITS,
                                SHARED_TRIPLE_LIMITS, SHARED_V2_RETENTION_POLICIES,
                                TRIPLE_NEIGHBORHOOD_LIMITS, TRIPLE_RESERVE_LIMITS)


def rehash(q):
    """Recompute downstream IDs so the verifier must reconstruct the contents."""
    q['executionBindingHash'] = canonical(q['executionBinding'])
    identity = dict(request_hash=q['requestHash'], plan_hash=q['planHash'],
                    execution_binding_hash=q['executionBindingHash'], expires=q['validity']['expiresAtMs'])
    out = q['kind'] == 'EXACT_OUT'
    if 'routeSettlements' in q:
        domain = 'exact-out-route-settlement/v1' if out else 'exact-in-route-settlement/v1'
        q['routeSettlementHash'] = canonical([domain, q['planHash'], q['routeSettlements']])
        identity['route_settlement_hash'] = q['routeSettlementHash']
    q['quoteId'] = ('xo-' if out else '') + canonical(identity)


class FixedReplayPolicyTest(unittest.TestCase):
    # Original and timeout-bound identities for the same offline configuration.
    ARB = ('4e9589799ad24931ad0916f9cf03fb3e1f18200071d4845c636ab1492e3415d4',
           '4da7078870a18e082c006693e1f92799981e884583e6f04c94824aa93ef2fdcf')
    SOL = ('cafea7639b065390d4509b1c1b1d339e86c36bb0873c01a2ff5d71215f5a24c5',
           'd549c9f9166db62c20e02965745b92a66407f85d31632f837bb931b89a7d5945')

    def test_only_one_generation_per_replay(self):
        for generation in (0, 1):
            policy = FixedReplayPolicy()
            for chain, pins in (('evm:42161', self.ARB), ('solana:localnet', self.SOL)):
                quote = dict(chainKey=chain, searchPolicyLimits=dict(quoteTimeoutMs=1500),
                             economicPolicyHash=pins[generation])
                self.assertEqual(policy.route_pin(quote), pins[0])
                self.assertEqual(quote['economicPolicyHash'], pins[generation])
                with self.assertRaisesRegex(ValueError, 'mixed fixed economic policies'):
                    policy.route_pin(dict(quote, economicPolicyHash=pins[1 - generation]))

    def test_reject_wrong_chain_and_rehashed_timeout(self):
        digest_1501 = '14b1b08fec35295b03b945e9b8622c23f6e4013f401138d4f43b5f17ddbd3451'
        for digest, timeout in ((self.SOL[1], 1500), ('0' * 64, 1500), (digest_1501, 1500),
                                (digest_1501, 1501), (self.ARB[0], 1501), (self.ARB[1], 1500.0)):
            with self.subTest(digest=digest, timeout=timeout), self.assertRaises(ValueError):
                FixedReplayPolicy().route_pin(dict(chainKey='evm:42161', economicPolicyHash=digest,
                                                    searchPolicyLimits=dict(quoteTimeoutMs=timeout)))


class SupplementPolicyTest(unittest.TestCase):
    """Cover /223 without captured grids. The fixed fingerprint is recomputed for these limits."""
    FIXED = dict(maxHops=3, maxCandidates=32, maxExpansions=256, maxPoolsPerHop=None, maxSplits=4, splitParts=20,
                 quoteTimeoutMs=1500, sharedV2DagIntegerSearch=dict(maxOrderAtoms=32, maxReplays=64))

    def quote(self, kind, strategies=('FORWARD_TOKEN_BEAM_V47', 'REVERSE_TOKEN_BEAM_V72')):
        limits = dict(self.FIXED, policyVersion=SUPPLEMENT_POLICY, supplement=dict(SUPPLEMENT_LIMITS),
            minIntermediateDegree=3, maxSharedIntegerPlans=4096, exactInSharedTripleRefinement=SHARED_TRIPLE_LIMITS,
            sharedTripleNeighborhood=TRIPLE_NEIGHBORHOOD_LIMITS, sharedTripleReserveSeeds=TRIPLE_RESERVE_LIMITS,
            sharedPairReserveSeeds=PAIR_RESERVE_LIMITS, sharedV2BranchTripleSeed=BRANCH_LIMITS_BY_POLICY[SUPPLEMENT_POLICY],
            sharedCurveSeeds=dict(maxPairs=4, maxProposalsPerPair=8),
            candidatePairProbePolicy='BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES',
            splitEvaluationPolicy='RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39',
            sharedV2DagRefinement=dict(maxReplays=32, policy='CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS'),
            sharedV2BranchSearch=dict(maxEvaluations=256, largeBranchParts=32),
            finalCandidateRetentionPolicy=grid_commitment.SHARED_V2_RETENTION,
            singleRouteCostSeedOrder='BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER',
            v3FeeRounding=dict(scope='INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR',
                policy='ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY',
                centerPolicy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND', maxActiveCentersPerPair=1,
                maxBoundariesPerPair=4, maxProposalsPerPair=2),
            baseMixedV3Split=dict(scope='BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR',
                policy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY',
                maxLegs=32, maxPairs=32, maxBoundariesPerPair=4, maxProposalsPerPair=2),
            v3ActiveRouteSplit=dict(scope='INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR',
                policy='ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND', maxRoutes=32, maxProposalsPerSubset=2),
            v3ActiveSharedSplit=dict(scope='SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3',
                policy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND',
                maxPairs=4, maxProposalsPerPair=4), **REQUEST_BUDGET_LIMITS, **BOUNDED_SEARCH_LIMITS)
        counts = dict.fromkeys(('bfsEdges', 'prices', 'verifications', 'added', 'traversalConsumed'), 0)
        flags = dict.fromkeys(('ran', 'bfsLimitHit', 'priceLimitHit', 'verificationLimitHit', 'candidateLimitHit',
                               'deadlineHit', 'traversalLimitHit'), False)
        candidate = dict(maxCandidates=32, maxExpansions=256, maxPoolsPerHop=None, maxHops=3,
            maxCandidateEvaluations=256, maxPathEvaluations=256, probeParts=20, retainedPaths=1,
            strategy=strategies[kind == 'EXACT_OUT'], supplement=dict(**counts, **flags),
            candidateLimitDropped=0, droppedLabels=0, poolLimitHit=False, searchWorkLimitHit=False,
            refinementDeadlineHit=False, traversalLimitHit=False, budgetExhausted=False,
            executionFeePruning=dict(reason='NOT_PROBED', paths=0, pathsLowerBound=False))
        quote = dict(chainKey='evm:1', kind=kind, economicPolicyHash='1' * 64, searchPolicyLimits=limits,
            estimateOnly=True, verification=dict(level='INDICATIVE', success=False),
            quality=dict(candidateSearch=candidate, quoteTimeoutMs=1500, budgetExhausted=False, budgetReasons=[],
                         optimalityClaim='HEURISTIC_WITHIN_SCOPE'))
        return self.commit(quote, strategies)

    @staticmethod
    def commit(quote, strategies=('FORWARD_TOKEN_BEAM_V47', 'REVERSE_TOKEN_BEAM_V72')):
        limits = quote['searchPolicyLimits']
        quote['searchPolicyHash'] = canonical(dict(version=limits['policyVersion'], limits=limits,
            economicPolicyHash=quote['economicPolicyHash'], exactInStrategy=strategies[0],
            exactOutStrategy=strategies[1]))
        return quote

    def test_supplement_is_bound_then_removed_from_the_fixed_fingerprint(self):
        fixed = canonical(dict(self.FIXED, maxSharedIntegerPlans=4096, sharedCurveSeeds=dict(maxPairs=4, maxProposalsPerPair=4),
            candidatePairProbePolicy='BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_AND_GAPS',
            splitEvaluationPolicy='RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38'))
        with mock.patch.object(grid_commitment, 'GRID_LIMITS', fixed):
            for kind in ('EXACT_IN', 'EXACT_OUT'):
                request, quote = dict(chainKey='evm:1', kind=kind), self.quote(kind)
                with self.subTest(kind=kind):
                    self.assertEqual(verify_search_policy(request, quote), quote['searchPolicyHash'])
                    for change in (None, dict(SUPPLEMENT_LIMITS, maxPrices=4097),
                                   dict(SUPPLEMENT_LIMITS, maxPrices=4096.0), dict(SUPPLEMENT_LIMITS, extra=1)):
                        changed = deepcopy(quote)
                        if change is None:
                            del changed['searchPolicyLimits']['supplement']
                        else:
                            changed['searchPolicyLimits']['supplement'] = change
                        with self.assertRaisesRegex(ValueError, 'supplement limits'):
                            verify_search_policy(request, self.commit(changed))
                    old = self.quote(kind, ('FORWARD_TOKEN_BEAM_V46', 'REVERSE_TOKEN_BEAM_V71'))
                    with self.assertRaisesRegex(ValueError, 'search policy'):
                        verify_search_policy(request, old)
                    with mock.patch.object(grid_commitment, 'GRID_LIMITS', '0' * 64), \
                            self.assertRaisesRegex(ValueError, 'fixed search limits'):
                        verify_search_policy(request, quote)


@unittest.skipUnless(os.environ.get('XONE_GRID_CASE_DIR'), 'requires captured EVM plan grids')
class EvmCommitmentTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = Path(os.environ['XONE_GRID_CASE_DIR'])
        cls.grid, _ = read(root / 'fixed_enriched_plan_grid.json')
        cls.cap, cls.cap_sha = read(root / 'fixed_evm_capability_grid.json')
        vm = root / 'plan-vm.json'
        cls.vm, _ = read(vm if vm.exists() else root / 'finalvm.json')
        verify(cls.grid, cls.cap, cls.cap_sha, cls.vm)

    def test_policy_without_addressed_identity(self):
        for kind in ('EXACT_IN', 'EXACT_OUT'):
            row = next(r for r in self.grid['rows'] if r['request']['kind'] == kind)
            req, quote = row['request'], row['response']
            # Remove addressed commitments, retaining the evidence for the
            # original pricing and optimality claim in both directions.
            fields = ('kind', 'quality', 'searchPolicyLimits', 'searchPolicyHash', 'economicPolicyHash',
                      'verification', 'costs', 'estimateOnly', 'executionSelectionHash')
            estimate = {k: deepcopy(quote[k]) for k in fields if k in quote}
            self.assertEqual(verify_search_policy(req, estimate), quote['searchPolicyHash'])
            if estimate['searchPolicyLimits']['policyVersion'] == 'quote-search-policy/223':
                for mutation in ('missing', 'tampered'):
                    changed = deepcopy(estimate)
                    if mutation == 'missing':
                        del changed['searchPolicyLimits']['supplement']
                    else:
                        changed['searchPolicyLimits']['supplement']['maxPrices'] = 4096.0
                    with self.subTest(kind=kind, mutation=mutation), self.assertRaisesRegex(ValueError,
                            'supplement limits'):
                        verify_search_policy(req, changed)
            if estimate['searchPolicyLimits']['policyVersion'] in SHARED_V2_RETENTION_POLICIES:
                missing = estimate.copy()
                del missing['verification']
                with self.assertRaisesRegex(ValueError, 'inconsistent verification result'):
                    verify_search_policy(req, missing)
            with self.assertRaisesRegex(ValueError, 'fixed search limits'):
                verify_search_policy(req, estimate, profile='process')
            with self.assertRaisesRegex(ValueError, 'unknown search profile'):
                verify_search_policy(req, estimate, profile='test')
            opposite = 'EXACT_OUT' if kind == 'EXACT_IN' else 'EXACT_IN'
            with self.assertRaisesRegex(ValueError, 'quote direction'):
                verify_search_policy(dict(req, kind=opposite), estimate)
            for field in ('maxHops', 'maxPathEvaluations', 'maxCandidateEvaluations', 'probeParts'):
                with self.subTest(kind=kind, field=field):
                    changed = deepcopy(estimate)
                    candidate = changed['quality']['candidateSearch']
                    candidate[field] = float(candidate[field])
                    with self.assertRaisesRegex(ValueError, 'effective search limits'):
                        verify_search_policy(req, changed)

    def test_input_ordered_split_policy_binds_the_actual_limits(self):
        row = next(r for r in self.grid['rows'] if r['request']['kind'] == 'EXACT_OUT')
        req, q = row['request'], deepcopy(row['response'])
        limits = q['searchPolicyLimits']
        if limits['policyVersion'] not in ('quote-search-policy/222', 'quote-search-policy/221',
                                           'quote-search-policy/220', 'quote-search-policy/219'):
            self.skipTest('requires /219 through /222 limits')

        def commit(split, forward='FORWARD_TOKEN_BEAM_V46', reverse='REVERSE_TOKEN_BEAM_V71'):
            limits['splitEvaluationPolicy'] = split
            q['searchPolicyHash'] = canonical(dict(
                version=limits['policyVersion'], economicPolicyHash=q['economicPolicyHash'],
                limits=limits, exactInStrategy=forward, exactOutStrategy=reverse))

        previous = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38'
        current = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39'
        commit(previous)
        old_hash = verify_search_policy(req, q)
        commit(current)
        self.assertNotEqual(verify_search_policy(req, q), old_hash)
        self.assertEqual(limits['splitEvaluationPolicy'], current)
        q['searchPolicyHash'] = old_hash
        with self.assertRaisesRegex(ValueError, 'search policy'):
            verify_search_policy(req, q)
        commit('RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V40')
        with self.assertRaisesRegex(ValueError, 'fixed search limits'):
            verify_search_policy(req, q)
        limits['policyVersion'] = 'quote-search-policy/218'
        for key in REQUEST_BUDGET_LIMITS:
            del limits[key]
        q['quality']['candidateSearch']['strategy'] = 'REVERSE_TOKEN_BEAM_V70'
        commit(previous, 'FORWARD_TOKEN_BEAM_V45', 'REVERSE_TOKEN_BEAM_V70')
        self.assertEqual(verify_search_policy(req, q), q['searchPolicyHash'])
        commit(current, 'FORWARD_TOKEN_BEAM_V45', 'REVERSE_TOKEN_BEAM_V70')
        with self.assertRaisesRegex(ValueError, 'fixed search limits'):
            verify_search_policy(req, q)

    def test_fixed_quote_ids_and_rehashed_bindings(self):
        for kind in ('EXACT_IN', 'EXACT_OUT'):
            index = next(i for i, r in enumerate(self.grid['rows']) if r['request']['kind'] == kind)
            original = self.grid['rows'][index]['response']
            control = deepcopy(original)
            rehash(control)
            self.assertEqual(control, original)
            for field in ('quoteId', 'searchPolicyHash', 'requestHash', 'caller', 'recipient',
                          'expiresAtMs', 'costsHash', 'protocolViewId', 'routeIndex', 'maxHops'):
                with self.subTest(kind=kind, mutation=field):
                    rows = self.grid['rows'].copy()
                    rows[index] = deepcopy(rows[index])
                    q = rows[index]['response']
                    binding = q['executionBinding']
                    if field == 'quoteId':
                        q[field] = ('xo-' if kind == 'EXACT_OUT' else '') + '0' * 64
                    else:
                        if field == 'maxHops':
                            q['searchPolicyLimits'][field] += 1
                        elif field == 'searchPolicyHash':
                            q[field] = '0' * 64
                        elif field == 'requestHash':
                            q[field] = binding[field] = '0' * 64
                        elif field in ('caller', 'recipient'):
                            binding[field] = '0x' + 'ab' * 20
                        elif field == 'expiresAtMs':
                            binding[field] += 1
                        elif field == 'costsHash':
                            binding[field] = '0' * 64
                        elif field == 'protocolViewId':
                            binding['steps'][0][field] = '0' * 64
                        else:
                            binding['steps'][0][field] = False  # JSON false is not index zero.
                        rehash(q)
                    self.assertNotEqual(q, original)
                    with self.assertRaises(ValueError):
                        verify(dict(self.grid, rows=rows), self.cap, self.cap_sha, self.vm)

    def test_original_addressed_rows_are_checked_even_after_vm_replay(self):
        cap = deepcopy(self.cap)
        row = next(r for r in cap['rows'] if 'execution_plan' in r)
        q = row['response']
        q['executionBinding']['steps'][0]['adapterVersion'] += '-changed'
        rehash(q)
        # The VM checks amounts, so the grid digest alone cannot attest the plan.
        sha = digest(json.dumps(cap).encode())
        with self.assertRaises(ValueError):
            verify(self.grid, cap, sha, dict(self.vm, grid_sha256=sha))

    def test_rehashed_whole_pool_view(self):
        grid = deepcopy(self.grid)
        rows = [r for r in grid['rows'] if r['archive_id'] == 'base-aerodrome-v2']
        self.assertEqual(len(rows), 4)
        for row in rows:
            q = row['response']
            profile, = q['protocolViewIds']
            q['protocolViewIds'][profile] = q['executionBinding']['steps'][0]['protocolViewId'] = '0' * 64
            rehash(q)
        with self.assertRaises(ValueError):
            verify(grid, self.cap, self.cap_sha, self.vm)

    def test_rehashed_factory(self):
        grid = deepcopy(self.grid)
        row = grid['rows'][1]
        q, plan = row['response'], row['execution_plan']
        self.assertIn('factory', q['routes'][0])
        q['routes'][0]['factory'] = '0x' + '12' * 20
        plan['allocation']['routes'] = deepcopy(q['routes'])
        plan['plan_hash'] = canonical({k: v for k, v in plan.items() if k != 'plan_hash'})
        q['executionBinding']['routesHash'] = canonical(q['routes'])
        q['executionBinding']['planHash'] = q['planHash'] = plan['plan_hash']
        rehash(q)
        with self.assertRaises(ValueError):
            verify(grid, self.cap, self.cap_sha, self.vm)

    def test_rehashed_search_budget(self):
        grid = deepcopy(self.grid)
        row = grid['rows'][0]
        q = row['response']
        limits = q['searchPolicyLimits']
        forward = q['quality']['candidateSearch']['strategy']
        reverse = grid['rows'][1]['response']['quality']['candidateSearch']['strategy']
        def sign():
            q['searchPolicyHash'] = canonical(dict(
                version=limits['policyVersion'], economicPolicyHash=q['economicPolicyHash'],
                limits=limits, exactInStrategy=forward, exactOutStrategy=reverse))
            q['requestHash'] = q['executionBinding']['requestHash'] = canonical(dict(
                request=dict(row['request'], constraints=None), view_id=q['quoteViewId'],
                policy=q['economicPolicyHash'], engine=q['engineVersion'],
                candidate_search=forward, search_policy_hash=q['searchPolicyHash']))
            rehash(q)
        sign()
        self.assertEqual(q, self.grid['rows'][0]['response'])
        original = limits['policyVersion']
        revision = int(original.split('/')[1])
        versions = range(200, 223)
        if revision in versions:
            for key, value in REQUEST_BUDGET_LIMITS.items():
                if revision >= 219:
                    del limits[key]
                else:
                    limits[key] = value
                sign()
                with self.assertRaisesRegex(ValueError, key):
                    verify(grid, self.cap, self.cap_sha, self.vm)
                if revision >= 219:
                    limits[key] = value
                else:
                    del limits[key]
            if revision >= 217:
                del limits['sharedV2BranchTripleSeed']
            else:
                limits['sharedV2BranchTripleSeed'] = BRANCH_TRIPLE_LIMITS
            sign()
            with self.assertRaisesRegex(ValueError, 'sharedV2BranchTripleSeed'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            if revision >= 217:
                limits['sharedV2BranchTripleSeed'] = BRANCH_LIMITS_BY_POLICY[original]
            else:
                del limits['sharedV2BranchTripleSeed']
            if revision >= 216:
                del limits['sharedPairReserveSeeds']
            else:
                limits['sharedPairReserveSeeds'] = PAIR_RESERVE_LIMITS
            sign()
            with self.assertRaisesRegex(ValueError, 'sharedPairReserveSeeds'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            if revision >= 216:
                limits['sharedPairReserveSeeds'] = PAIR_RESERVE_LIMITS
            else:
                del limits['sharedPairReserveSeeds']
            if revision >= 215:
                del limits['sharedTripleReserveSeeds']
            else:
                limits['sharedTripleReserveSeeds'] = TRIPLE_RESERVE_LIMITS
            sign()
            with self.assertRaisesRegex(ValueError, 'sharedTripleReserveSeeds'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            if revision >= 215:
                limits['sharedTripleReserveSeeds'] = TRIPLE_RESERVE_LIMITS
            else:
                del limits['sharedTripleReserveSeeds']
            if revision >= 214:
                del limits['sharedTripleNeighborhood']
            else:
                limits['sharedTripleNeighborhood'] = TRIPLE_NEIGHBORHOOD_LIMITS
            sign()
            with self.assertRaisesRegex(ValueError, 'sharedTripleNeighborhood'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            if revision >= 214:
                limits['sharedTripleNeighborhood'] = TRIPLE_NEIGHBORHOOD_LIMITS
            else:
                del limits['sharedTripleNeighborhood']
            if revision >= 213:
                del limits['exactInSharedTripleRefinement']
            else:
                limits['exactInSharedTripleRefinement'] = SHARED_TRIPLE_LIMITS
            sign()
            with self.assertRaisesRegex(ValueError, 'exactInSharedTripleRefinement'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            if revision >= 213:
                limits['exactInSharedTripleRefinement'] = SHARED_TRIPLE_LIMITS
            else:
                del limits['exactInSharedTripleRefinement']
            bounded_limits = dict(maxFeeProbePaths=32, feeProbePlanDivisor=2, feeProbeTimeDivisor=4,
                                  maxIndependentGridParts=32, minIndependentGridEvaluations=3)
            for key, value in dict(bounded_limits, minIntermediateDegree=3).items():
                introduced = 211 if key == 'minIntermediateDegree' else 210
                limits[key] = value + 1 if revision >= introduced else value
                sign()
                with self.subTest(key=key), self.assertRaisesRegex(ValueError, key):
                    verify(grid, self.cap, self.cap_sha, self.vm)
                if revision >= introduced:
                    limits[key] = value
                else:
                    del limits[key]
            # Use valid limits for the other version to isolate the strategy
            # mismatch, even when all downstream commitments are rebuilt.
            probes = limits['candidatePairProbePolicy']
            legacy = 'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_AND_GAPS'
            tails = 'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_AND_TAILS'
            edges = 'BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES'
            gross = 'KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT'
            priced = 'FULL_COST_WHEN_COMPARABLE_WITH_GROSS_AND_SPLIT_FALLBACK'
            connected = 'FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_AND_CONNECTED_INTERMEDIATE'
            shared_v2 = 'FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_CONNECTED_AND_SHARED_V2'

            def retention(version):
                if version >= 211:
                    return shared_v2 if version >= 212 else connected
                return priced if version >= 209 else gross

            limits['finalCandidateRetentionPolicy'] = connected if revision >= 212 else gross if revision >= 209 else priced
            sign()
            with self.assertRaisesRegex(ValueError, 'finalCandidateRetentionPolicy'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            limits['finalCandidateRetentionPolicy'] = retention(revision)
            mixed = dict(scope='BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR',
                         policy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY',
                         maxLegs=32, maxPairs=32, maxBoundariesPerPair=4, maxProposalsPerPair=2)
            rounding = limits['v3FeeRounding'].copy()
            center = dict(centerPolicy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND',
                          maxActiveCentersPerPair=1)
            legacy_rounding = {k: v for k, v in rounding.items() if k not in center}
            active_rounding = {**legacy_rounding, **center}
            invalid = [active_rounding]
            if revision >= 205:
                invalid = [legacy_rounding, dict(rounding, maxActiveCentersPerPair=True),
                           dict(rounding, centerPolicy='RESERVE_BOUND_ONLY')]
            for altered in invalid:
                limits['v3FeeRounding'] = altered
                sign()
                with self.assertRaisesRegex(ValueError, 'v3FeeRounding'):
                    verify(grid, self.cap, self.cap_sha, self.vm)
            limits['v3FeeRounding'] = rounding
            routes = dict(scope='INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR',
                          policy='ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND',
                          maxRoutes=32, maxProposalsPerSubset=2)
            if revision >= 206:
                for altered in (dict(routes, maxRoutes=33), dict(routes, maxProposalsPerSubset=3),
                                dict(routes, scope='ALL_ROUTES'), dict(routes, policy='RESERVE_BOUND_ONLY')):
                    limits['v3ActiveRouteSplit'] = altered
                    sign()
                    with self.assertRaisesRegex(ValueError, 'v3ActiveRouteSplit'):
                        verify(grid, self.cap, self.cap_sha, self.vm)
                del limits['v3ActiveRouteSplit']
            else:
                limits['v3ActiveRouteSplit'] = routes
            sign()
            with self.assertRaisesRegex(ValueError, 'v3ActiveRouteSplit'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            if revision >= 206:
                limits['v3ActiveRouteSplit'] = routes
            else:
                del limits['v3ActiveRouteSplit']
            shared = dict(scope='SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3',
                          policy='ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND',
                          maxPairs=4, maxProposalsPerPair=4)
            if revision >= 207:
                limits['sharedCurveSeeds']['maxProposalsPerPair'] = 4
                sign()
                with self.assertRaisesRegex(ValueError, 'sharedCurveSeeds'):
                    verify(grid, self.cap, self.cap_sha, self.vm)
                limits['sharedCurveSeeds']['maxProposalsPerPair'] = 8
                limits['sharedCurveSeeds']['maxPairs'] = 5
                sign()
                with self.assertRaisesRegex(ValueError, 'fixed search limits'):
                    verify(grid, self.cap, self.cap_sha, self.vm)
                limits['sharedCurveSeeds']['maxPairs'] = 4
                for altered in (dict(shared, maxPairs=5), dict(shared, maxProposalsPerPair=3),
                                dict(shared, scope='ALL_ROUTES'), dict(shared, policy='RESERVE_BOUND_ONLY')):
                    limits['v3ActiveSharedSplit'] = altered
                    sign()
                    with self.assertRaisesRegex(ValueError, 'v3ActiveSharedSplit'):
                        verify(grid, self.cap, self.cap_sha, self.vm)
                del limits['v3ActiveSharedSplit']
            else:
                limits['sharedCurveSeeds']['maxProposalsPerPair'] = 8
                sign()
                with self.assertRaisesRegex(ValueError, 'fixed search limits'):
                    verify(grid, self.cap, self.cap_sha, self.vm)
                limits['sharedCurveSeeds']['maxProposalsPerPair'] = 4
                limits['v3ActiveSharedSplit'] = shared
            sign()
            with self.assertRaisesRegex(ValueError, 'v3ActiveSharedSplit'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            if revision >= 207:
                limits['v3ActiveSharedSplit'] = shared
            else:
                del limits['v3ActiveSharedSplit']
            if revision >= 204:
                for key in ('maxLegs', 'maxPairs', 'maxBoundariesPerPair', 'maxProposalsPerPair'):
                    limits['baseMixedV3Split'] = {**mixed, key: mixed[key] + 1}
                    sign()
                    with self.assertRaisesRegex(ValueError, 'baseMixedV3Split'):
                        verify(grid, self.cap, self.cap_sha, self.vm)
                limits.pop('baseMixedV3Split')
            else:
                limits['baseMixedV3Split'] = mixed
            sign()
            with self.assertRaisesRegex(ValueError, 'baseMixedV3Split'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            for other in versions:
                # Search policy revisions can retain the same pair of routing strategies.
                if (other == revision or (203 <= other <= 207 and 203 <= revision <= 207)
                        or (208 <= other <= 210 and 208 <= revision <= 210)
                        or (212 <= other <= 215 and 212 <= revision <= 215)
                        or (216 <= other <= 218 and 216 <= revision <= 218)):
                    continue
                limits['policyVersion'] = f'quote-search-policy/{other}'
                if other < 219:
                    limits['splitEvaluationPolicy'] = 'RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38'
                for key, value in REQUEST_BUDGET_LIMITS.items():
                    if other >= 219:
                        limits[key] = value
                    else:
                        limits.pop(key, None)
                if other >= 217:
                    limits['sharedV2BranchTripleSeed'] = BRANCH_LIMITS_BY_POLICY[limits['policyVersion']]
                else:
                    limits.pop('sharedV2BranchTripleSeed', None)
                if other >= 216:
                    limits['sharedPairReserveSeeds'] = PAIR_RESERVE_LIMITS
                else:
                    limits.pop('sharedPairReserveSeeds', None)
                if other >= 215:
                    limits['sharedTripleReserveSeeds'] = TRIPLE_RESERVE_LIMITS
                else:
                    limits.pop('sharedTripleReserveSeeds', None)
                if other >= 214:
                    limits['sharedTripleNeighborhood'] = TRIPLE_NEIGHBORHOOD_LIMITS
                else:
                    limits.pop('sharedTripleNeighborhood', None)
                if other >= 213:
                    limits['exactInSharedTripleRefinement'] = SHARED_TRIPLE_LIMITS
                else:
                    limits.pop('exactInSharedTripleRefinement', None)
                candidate = q['quality']['candidateSearch']
                if other >= 219 and revision >= 219:
                    # These revisions share both identifiers. Exercise a stale strategy explicitly.
                    candidate['strategy'] = 'FORWARD_TOKEN_BEAM_V45'
                if other >= 210:
                    limits.update(bounded_limits)
                    candidate['executionFeePruning'] = dict(reason='NOT_PROBED', paths=0, pathsLowerBound=False,
                                                             simulationAttempts=0)
                else:
                    for key in bounded_limits:
                        limits.pop(key, None)
                    candidate.get('executionFeePruning', {}).pop('pathsLowerBound', None)
                if other >= 211:
                    limits['minIntermediateDegree'] = 3
                else:
                    limits.pop('minIntermediateDegree', None)
                limits['finalCandidateRetentionPolicy'] = retention(other)
                limits['candidatePairProbePolicy'] = edges if other >= 208 else tails if other >= 203 else legacy
                limits['v3FeeRounding'] = active_rounding if other >= 205 else legacy_rounding
                limits['sharedCurveSeeds']['maxProposalsPerPair'] = 8 if other >= 207 else 4
                if other >= 207:
                    limits['v3ActiveSharedSplit'] = shared
                else:
                    limits.pop('v3ActiveSharedSplit', None)
                if other >= 206:
                    limits['v3ActiveRouteSplit'] = routes
                else:
                    limits.pop('v3ActiveRouteSplit', None)
                if other >= 204:
                    limits['baseMixedV3Split'] = mixed
                else:
                    limits.pop('baseMixedV3Split', None)
                sign()
                with self.assertRaisesRegex(ValueError, 'search policy'):
                    verify(grid, self.cap, self.cap_sha, self.vm)
            limits.clear()
            q['quality'] = deepcopy(self.grid['rows'][0]['response']['quality'])
            limits.update(self.grid['rows'][0]['response']['searchPolicyLimits'])
            limits['candidatePairProbePolicy'] = edges if probes == tails else tails
            sign()
            with self.assertRaisesRegex(ValueError, 'candidatePairProbePolicy|fixed search limits'):
                verify(grid, self.cap, self.cap_sha, self.vm)
            limits['candidatePairProbePolicy'] = probes
        limits['maxHops'] += 1
        sign()
        with self.assertRaises(ValueError):
            verify(grid, self.cap, self.cap_sha, self.vm)


@unittest.skipUnless(os.environ.get('XONE_GRID_CASE_DIR') and os.environ.get('XONE_LOCAL_BANK_REPORTS'),
                     'requires local Bank plan grid, snapshot and native references')
class BankCommitmentTest(unittest.TestCase):
    def test_rehashed_two_hop_order_and_settlement(self):
        grid, _ = read(Path(os.environ['XONE_GRID_CASE_DIR']) / 'local_bank_plan_grid.json')
        snapshot, _ = read(Path(os.environ['XONE_LOCAL_BANK_REPORTS']) / 'restarted-snapshot.json')
        _, generation = bank.validate_grid(grid, snapshot)
        pools = {p['pool_id']: p for p in snapshot['pools']}
        oracle = bank.Oracle()
        checked = []
        for row in grid['rows']:
            q = row['response']
            if len(q['executionBinding']['steps']) != 2:
                continue
            bank.compare(row, snapshot, pools, oracle, {}, generation)
            control = deepcopy(q)
            rehash(control)
            self.assertEqual(control, q)
            checked.append(q['kind'])
            for field in ('steps', 'touchedPoolIds', 'allowedProtocols', 'routeSettlementHash'):
                with self.subTest(kind=q['kind'], sell=row['request']['sellToken'], mutation=field):
                    bad = deepcopy(row)
                    quote = bad['response']
                    if field == 'routeSettlementHash':
                        quote[field] = '0' * 64
                    else:
                        quote['executionBinding'][field].reverse()
                        rehash(quote)
                    self.assertNotEqual(quote, q)
                    with self.assertRaises(ValueError):
                        bank.compare(bad, snapshot, pools, oracle, {}, generation)
        self.assertCountEqual(checked, ['EXACT_IN', 'EXACT_OUT'] * 2)


if __name__ == '__main__':
    unittest.main()
