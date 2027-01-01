import copy
import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

import joint_quote_window as joint

LEGACY_PROBES = "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_AND_GAPS"
TAIL_PROBES = "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_AND_TAILS"


class QuoteWindowTest(unittest.TestCase):
    def setUp(self):
        self.request = {"chainKey": "solana:localnet", "kind": "EXACT_OUT", "verification": "FAST",
                        "sellToken": "mint-a", "buyToken": "mint-b",
                        "buyAmount": "31", "maxSellAmount": "90"}
        self.paths = [[{"pool_id": "pool-a", "protocol": "orca-whirlpools-static",
                        "zero_for_one": True, "to": "mint-b"}]]
        self.quote = {"kind": "EXACT_OUT", "chainKey": "solana:localnet", "quoteViewId": "view-51",
                      "snapshotRef": {"block": {"chain_key": "solana:localnet", "number_or_slot": 51,
                                               "hash": "finalized-51", "timestamp_ms": 1000},
                                      "writer_epoch": 2, "canonical_epoch": 4, "online_generation": 5},
                      "buyAmount": "31", "requiredSellAmount": "71", "grossBuyAmount": "35",
                      "unusedInputBudget": "19", "routes": [{"amount_in": "71", "amount_out": "35",
                                                               "target_output": "31"}],
                      "quality": {"budgetExhausted": True, "singleRouteBaseline": {
                          "requiredSellAmount": "73", "grossBuyAmount": "31"},
                          "candidateSearch": {"maxHops": 3, "maxCandidates": 12, "maxExpansions": 1000,
                                              "probeParts": 8, "strategy": "REVERSE_TOKEN_BEAM_V2"},
                          "retainedAllocationScope": {"version": 1,
                              "pathOrderSha256": joint.retained_path_binding(self.paths), "pathCount": 1,
                              "maxSplits": 1, "gridParts": 8, "maxEvaluations": 1000,
                              "rounding": "CUMULATIVE_FLOOR_ATOMIC_UNITS", "eachCandidateAtMostOnce": True}},
                      "verification": {"level": "INDICATIVE", "success": False}}
        self.rule = {"max_snapshot_age_ms": 500, "clock_skew_ms": 20, "p99_ms": 70,
                     "snapshot_floor": {"canonical_epoch": 4}, "availability": "serve",
                     "min_success_ratio": 1, "max_oracle_gap_atoms": "4", "min_oracle_matches": 1}

    def supplement_quote(self, ran=False):
        work = {"ran": ran, "bfsEdges": 2 if ran else 0, "prices": 3 if ran else 0,
                "verifications": 1 if ran else 0, "added": 1 if ran else 0,
                "traversalConsumed": 0, "bfsLimitHit": False, "priceLimitHit": False,
                "verificationLimitHit": False, "candidateLimitHit": False,
                "deadlineHit": False, "traversalLimitHit": False}
        return {"estimateOnly": True, "verification": {"level": "INDICATIVE", "success": False},
                "searchPolicyLimits": {"policyVersion": "quote-search-policy/223",
                    "supplement": dict(joint.SUPPLEMENT_LIMITS)},
                "quality": {"budgetExhausted": ran,
                    "budgetReasons": ["SEARCH_WORK_LIMIT"] if ran else [],
                    "optimalityClaim": "HEURISTIC_WITHIN_SCOPE",
                    "candidateSearch": {"candidateLimitDropped": 0, "droppedLabels": 0,
                        "poolLimitHit": False, "searchWorkLimitHit": ran,
                        "refinementDeadlineHit": False, "traversalLimitHit": False,
                        "budgetExhausted": ran, "retainedPaths": 2,
                        "supplement": work}}}

    def test_supplement_rejects_invalid_limits_counts_and_reason_flags(self):
        self.assertFalse(joint.validate_candidate_supplement(self.supplement_quote())["ran"])
        active = self.supplement_quote(True)
        self.assertEqual(joint.validate_candidate_supplement(active)["added"], 1)
        joint.audit_candidate_budget(active)
        cases = (
            ("invalid supplement limits", lambda q: q["searchPolicyLimits"].update(supplement={"maxPrices": 4096.0})),
            ("invalid supplement limits", lambda q: q["searchPolicyLimits"]["supplement"].pop("maxPrices")),
            ("invalid supplement limits", lambda q: q["searchPolicyLimits"].update(supplement=dict(joint.SUPPLEMENT_LIMITS, extra=1))),
            ("missing candidate supplement", lambda q: q["quality"]["candidateSearch"].pop("supplement")),
            ("invalid supplement count", lambda q: q["quality"]["candidateSearch"]["supplement"].update(prices=-1)),
            ("invalid supplement count", lambda q: q["quality"]["candidateSearch"]["supplement"].update(prices=True)),
            ("supplement count without run", lambda q: q["quality"]["candidateSearch"]["supplement"].update(prices=1)),
            ("supplement flag without run", lambda q: q["quality"]["candidateSearch"]["supplement"].update(deadlineHit=True)),
            ("supplement candidates exceed retained paths", lambda q: q["quality"]["candidateSearch"].update(retainedPaths=0, supplement={**q["quality"]["candidateSearch"]["supplement"], "ran": True, "added": 1})),
        )
        for reason, mutate in cases:
            bad = copy.deepcopy(self.supplement_quote())
            mutate(bad)
            with self.subTest(reason=reason), self.assertRaisesRegex(ValueError, reason):
                (joint.audit_bounded_search(bad) if reason == "invalid supplement limits"
                 else joint.audit_candidate_budget(bad) if reason == "missing candidate supplement"
                 else joint.validate_candidate_supplement(bad))

        ran = self.supplement_quote(True)
        ran["quality"]["candidateSearch"].update(searchWorkLimitHit=False)
        with self.assertRaisesRegex(ValueError, "supplement ran without primary truncation"):
            joint.audit_candidate_budget(ran)

        for flag, reason in (("bfsLimitHit", "SEARCH_WORK_LIMIT"), ("priceLimitHit", "SEARCH_WORK_LIMIT"),
                             ("verificationLimitHit", "SEARCH_WORK_LIMIT"), ("candidateLimitHit", "CANDIDATE_LIMIT"),
                             ("deadlineHit", "CANDIDATE_DEADLINE"), ("traversalLimitHit", "TRAVERSAL_LIMIT")):
            bad = self.supplement_quote(True)
            bad["quality"]["candidateSearch"].update(candidateLimitDropped=0,
                searchWorkLimitHit=False, poolLimitHit=True, budgetExhausted=True)
            bad["quality"]["candidateSearch"]["supplement"][flag] = True
            bad["quality"]["budgetReasons"] = ["POOL_LIMIT"]
            with self.assertRaisesRegex(ValueError, "candidate reason mismatch"):
                joint.audit_candidate_budget(bad)
            bad["quality"]["budgetReasons"].append(reason)
            joint.audit_candidate_budget(bad)

        old = self.supplement_quote()
        old["searchPolicyLimits"] = {"policyVersion": "quote-search-policy/222"}
        with self.assertRaisesRegex(ValueError, "legacy policy claims candidate supplement"):
            joint.validate_candidate_supplement(old)
        old_limits = self.supplement_quote()
        old_limits["searchPolicyLimits"] = {"policyVersion": "quote-search-policy/222",
            "supplement": dict(joint.SUPPLEMENT_LIMITS)}
        old_limits["quality"]["candidateSearch"].pop("supplement")
        with self.assertRaisesRegex(ValueError, "invalid supplement limits"):
            joint.audit_bounded_search(old_limits)
        extra_reason = self.supplement_quote()
        extra_reason["quality"]["budgetReasons"] = ["SEARCH_WORK_LIMIT"]
        with self.assertRaisesRegex(ValueError, "candidate reason mismatch"):
            joint.audit_candidate_budget(extra_reason)

    def test_supplement_retained_paths_bind_main_candidates_only(self):
        quote = self.supplement_quote()
        quote.update(kind="EXACT_OUT", buyAmount="10")
        quote["quality"]["candidateSearch"].update(maxHops=1, maxCandidates=2,
            maxExpansions=10, probeParts=1, strategy="REVERSE_TOKEN_BEAM_V72")
        quote["quality"]["retainedAllocationScope"] = {
            "version": 1, "pathOrderSha256": "a" * 64, "pathCount": 2,
            "maxSplits": 1, "gridParts": 1, "maxEvaluations": 1,
            "rounding": "CUMULATIVE_FLOOR_ATOMIC_UNITS", "eachCandidateAtMostOnce": True}
        self.assertIsNotNone(joint.scope_binding(quote))
        search, scope = quote["quality"]["candidateSearch"], quote["quality"]["retainedAllocationScope"]
        search["retainedPaths"] = 4
        with self.assertRaisesRegex(ValueError, "does not match ordinary candidates"):
            joint.scope_binding(quote)
        # Added routes count as retained paths without using primary candidate slots.
        search["retainedPaths"] = scope["pathCount"] = 3
        with self.assertRaisesRegex(ValueError, "retained path count exceeds candidate limit"):
            joint.scope_binding(quote)
        search["supplement"].update(ran=True, added=1)
        self.assertIsNotNone(joint.scope_binding(quote))
        quote["searchPolicyLimits"] = {"policyVersion": "quote-search-policy/222"}
        del search["supplement"]
        with self.assertRaisesRegex(ValueError, "retained path count exceeds candidate limit"):
            joint.scope_binding(quote)

    def test_shared_budget_accumulates_across_bases_but_not_across_search_kinds(self):
        self.quote["searchPolicyLimits"] = dict(policyVersion="quote-search-policy/194",
            candidatePairProbePolicy=LEGACY_PROBES,
            sharedV2BranchSearch=dict(maxEvaluations=256, largeBranchParts=32),
            sharedV2DagIntegerSearch=dict(maxOrderAtoms=32, maxReplays=64),
            sharedV2DagRefinement=dict(maxReplays=32, policy="ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS"))
        self.quote["economicPolicyHash"] = "a" * 64
        self.quote["quality"]["candidateSearch"]["strategy"] = "REVERSE_TOKEN_BEAM_V61"
        self.quote["searchPolicyHash"] = joint.digest(dict(version="quote-search-policy/194",
            limits=self.quote["searchPolicyLimits"], economicPolicyHash="a" * 64,
            exactInStrategy="FORWARD_TOKEN_BEAM_V36", exactOutStrategy="REVERSE_TOKEN_BEAM_V61"))
        rows = {flow: dict(attempts=2, branchEvaluations=300, branchTruncated=False,
                           integerReplays=0, integerTruncated=False, refinementReplays=0, refinementTruncated=False)
                for flow in ("sharedPrefix", "sharedSuffix", "sharedDag")}
        rows["sharedDag"].update(refinementReplays=64, refinementTruncated=True, integerReplays=100)
        self.quote["quality"].update(sharedRefinementDeadlineHit=False, sharedSearch=rows,
                                     budgetReasons=["SHARED_DAG_REFINEMENT_LIMIT"])
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        with self.assertRaises(ValueError):
            joint.audit_shared_search(dict(self.quote, searchPolicyHash="b" * 64))
        for field, value in (("attempts", 1), ("refinementReplays", 65), ("refinementReplays", 31), ("integerReplays", 129),
                             ("branchEvaluations", 513), ("refinementTruncated", False), ("branchTruncated", 0)):
            with self.subTest(field=field), self.assertRaises(ValueError):
                joint.audit_shared_search({**self.quote, "quality": dict(self.quote["quality"],
                    sharedSearch={**rows, "sharedDag": {**rows["sharedDag"], field: value}})})
        rows["sharedSuffix"]["integerReplays"] = 1
        with self.assertRaises(ValueError):
            joint.audit_shared_search(self.quote)

    def test_direct_retention_strategy_and_policy_are_committed_together(self):
        limits = dict(policyVersion="quote-search-policy/196",
            candidatePairProbePolicy=LEGACY_PROBES,
            finalCandidateRetentionPolicy="KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_MISSING_FULL_DIRECT",
            sharedV2BranchSearch=dict(maxEvaluations=256, largeBranchParts=32),
            sharedV2DagIntegerSearch=dict(maxOrderAtoms=32, maxReplays=64),
            sharedV2DagRefinement=dict(maxReplays=32, policy="ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS"))
        rows = {flow: dict(attempts=1, branchEvaluations=0, branchTruncated=False,
                           integerReplays=0, integerTruncated=False, refinementReplays=0, refinementTruncated=False)
                for flow in ("sharedPrefix", "sharedSuffix", "sharedDag")}
        self.quote.update(searchPolicyLimits=limits, economicPolicyHash="a" * 64)
        quality = self.quote["quality"]
        quality.update(sharedRefinementDeadlineHit=False, sharedSearch=rows, budgetReasons=["CANDIDATE_LIMIT"])
        quality["candidateSearch"]["strategy"] = "REVERSE_TOKEN_BEAM_V62"

        def commit(forward="FORWARD_TOKEN_BEAM_V37", reverse="REVERSE_TOKEN_BEAM_V62"):
            self.quote["searchPolicyHash"] = joint.digest(dict(version=limits["policyVersion"], limits=limits,
                economicPolicyHash="a" * 64, exactInStrategy=forward, exactOutStrategy=reverse))

        commit()
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        limits["singleRouteCostSeedOrder"] = "BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER"
        commit()
        with self.assertRaisesRegex(ValueError, "legacy policy claims fee seed order"):
            joint.audit_shared_search(self.quote)
        limits["policyVersion"] = "quote-search-policy/197"
        with self.assertRaisesRegex(ValueError, "invalid shared search policy commitment"):
            joint.audit_shared_search(self.quote)
        commit()
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        order = limits.pop("singleRouteCostSeedOrder")
        commit()
        with self.assertRaisesRegex(ValueError, "invalid fee seed order"):
            joint.audit_shared_search(self.quote)
        limits["singleRouteCostSeedOrder"] = "GROSS_ONLY"
        commit()
        with self.assertRaisesRegex(ValueError, "invalid fee seed order"):
            joint.audit_shared_search(self.quote)
        limits["singleRouteCostSeedOrder"] = order
        commit()
        quality["candidateSearch"]["strategy"] = "REVERSE_TOKEN_BEAM_V61"
        with self.assertRaises(ValueError):
            joint.audit_shared_search(self.quote)
        quality["candidateSearch"]["strategy"] = "REVERSE_TOKEN_BEAM_V62"
        limits["policyVersion"] = "quote-search-policy/198"
        commit()
        with self.assertRaisesRegex(ValueError, "invalid direct retention policy"):
            joint.audit_shared_search(self.quote)
        limits["finalCandidateRetentionPolicy"] = "KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT"
        commit()
        with self.assertRaisesRegex(ValueError, "invalid shared search policy commitment"):
            joint.audit_shared_search(self.quote)
        quality["candidateSearch"]["strategy"] = "REVERSE_TOKEN_BEAM_V63"
        commit("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63")
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        self.assertEqual(joint.shared_candidate_version("dag", self.quote), "dag/6")
        limits["policyVersion"] = "quote-search-policy/199"
        commit("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63")
        with self.assertRaisesRegex(ValueError, "wrong shared search limits"):
            joint.audit_shared_search(self.quote)
        limits["sharedV2DagRefinement"]["policy"] = "CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS"
        commit("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63")
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        self.assertEqual(joint.shared_candidate_version("dag", self.quote), "dag/7")
        limits["v3FeeRounding"] = dict(
            scope="INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR",
            policy="ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY",
            maxBoundariesPerPair=4, maxProposalsPerPair=2)
        commit("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63")
        with self.assertRaisesRegex(ValueError, "legacy policy claims V3 fee rounding"):
            joint.audit_shared_search(self.quote)
        limits["policyVersion"] = "quote-search-policy/200"
        commit("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63")
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        self.assertEqual(joint.shared_candidate_version("dag", self.quote), "dag/7")
        limits["v3FeeRounding"]["maxProposalsPerPair"] = 3
        commit("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63")
        with self.assertRaisesRegex(ValueError, "invalid V3 fee rounding policy"):
            joint.audit_shared_search(self.quote)
        limits["v3FeeRounding"]["maxProposalsPerPair"] = 2
        # Bind each revision to its own pair of strategy IDs and probe policy.
        for revision, expected, stale in (
            (200, ("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63"),
                  ("FORWARD_TOKEN_BEAM_V39", "REVERSE_TOKEN_BEAM_V64")),
            (201, ("FORWARD_TOKEN_BEAM_V39", "REVERSE_TOKEN_BEAM_V64"),
                  ("FORWARD_TOKEN_BEAM_V40", "REVERSE_TOKEN_BEAM_V65")),
            (202, ("FORWARD_TOKEN_BEAM_V40", "REVERSE_TOKEN_BEAM_V65"),
                  ("FORWARD_TOKEN_BEAM_V39", "REVERSE_TOKEN_BEAM_V64")),
            (203, ("FORWARD_TOKEN_BEAM_V41", "REVERSE_TOKEN_BEAM_V66"),
                  ("FORWARD_TOKEN_BEAM_V40", "REVERSE_TOKEN_BEAM_V65")),
        ):
            limits["policyVersion"] = f"quote-search-policy/{revision}"
            limits["candidatePairProbePolicy"] = TAIL_PROBES if revision == 203 else LEGACY_PROBES
            for direction, kind in enumerate(("EXACT_IN", "EXACT_OUT")):
                self.quote.update(kind=kind, sellAmount="71")
                quality["candidateSearch"]["strategy"] = expected[direction]
                commit(*expected)
                self.assertEqual(joint.audit_shared_search(self.quote), rows)
                self.assertEqual(joint.shared_candidate_version("dag", self.quote), "dag/7")
                limits["candidatePairProbePolicy"] = LEGACY_PROBES if revision == 203 else TAIL_PROBES
                commit(*expected)
                with self.assertRaisesRegex(ValueError, "invalid candidate pair probe policy"):
                    joint.audit_shared_search(self.quote)
                limits["candidatePairProbePolicy"] = TAIL_PROBES if revision == 203 else LEGACY_PROBES
                commit(*expected)
                quality["candidateSearch"]["strategy"] = stale[direction]
                with self.assertRaisesRegex(ValueError, "invalid shared search policy commitment"):
                    joint.audit_shared_search(self.quote)
                commit(*stale)
                with self.assertRaisesRegex(ValueError, "invalid shared search policy commitment"):
                    joint.audit_shared_search(self.quote)
        quality["candidateSearch"]["strategy"] = "REVERSE_TOKEN_BEAM_V66"
        strategies = ("FORWARD_TOKEN_BEAM_V41", "REVERSE_TOKEN_BEAM_V66")
        limits["baseMixedV3Split"] = dict(
            scope="BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR",
            policy="ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY",
            maxLegs=32, maxPairs=32, maxBoundariesPerPair=4, maxProposalsPerPair=2)
        commit(*strategies)
        with self.assertRaisesRegex(ValueError, "legacy policy claims Base mixed V3 split"):
            joint.audit_shared_search(self.quote)
        limits["policyVersion"] = "quote-search-policy/204"
        for direction, kind in enumerate(("EXACT_IN", "EXACT_OUT")):
            self.quote["kind"] = kind
            quality["candidateSearch"]["strategy"] = strategies[direction]
            commit(*strategies)
            self.assertEqual(joint.audit_shared_search(self.quote), rows)
            mixed = limits.pop("baseMixedV3Split")
            commit(*strategies)
            with self.assertRaisesRegex(ValueError, "invalid Base mixed V3 split policy"):
                joint.audit_shared_search(self.quote)
            for key in ("maxLegs", "maxPairs", "maxBoundariesPerPair", "maxProposalsPerPair"):
                limits["baseMixedV3Split"] = {**mixed, key: mixed[key] + 1}
                commit(*strategies)
                with self.assertRaisesRegex(ValueError, "invalid Base mixed V3 split policy"):
                    joint.audit_shared_search(self.quote)
            limits["baseMixedV3Split"] = mixed
        rounding = limits["v3FeeRounding"]
        active = dict(rounding, centerPolicy="ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND",
                      maxActiveCentersPerPair=1)
        limits["v3FeeRounding"] = active
        commit(*strategies)
        with self.assertRaisesRegex(ValueError, "invalid V3 fee rounding policy"):
            joint.audit_shared_search(self.quote)
        limits["policyVersion"] = "quote-search-policy/205"
        for direction, kind in enumerate(("EXACT_IN", "EXACT_OUT")):
            self.quote["kind"] = kind
            quality["candidateSearch"]["strategy"] = strategies[direction]
            for invalid in (rounding, dict(active, maxActiveCentersPerPair=True),
                            dict(active, centerPolicy="RESERVE_BOUND_ONLY")):
                limits["v3FeeRounding"] = invalid
                commit(*strategies)
                with self.assertRaisesRegex(ValueError, "invalid V3 fee rounding policy"):
                    joint.audit_shared_search(self.quote)
            limits["v3FeeRounding"] = active
            commit(*strategies)
            self.assertEqual(joint.audit_shared_search(self.quote), rows)
        routes = dict(scope="INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR",
                      policy="ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND",
                      maxRoutes=32, maxProposalsPerSubset=2)
        limits["v3ActiveRouteSplit"] = routes
        commit(*strategies)
        with self.assertRaisesRegex(ValueError, "legacy policy claims V3 active route split"):
            joint.audit_shared_search(self.quote)
        limits["policyVersion"] = "quote-search-policy/206"
        for direction, kind in enumerate(("EXACT_IN", "EXACT_OUT")):
            self.quote["kind"] = kind
            quality["candidateSearch"]["strategy"] = strategies[direction]
            del limits["v3ActiveRouteSplit"]
            commit(*strategies)
            with self.assertRaisesRegex(ValueError, "invalid V3 active route split policy"):
                joint.audit_shared_search(self.quote)
            for invalid in (dict(routes, maxRoutes=33), dict(routes, maxProposalsPerSubset=3),
                            dict(routes, scope="ALL_ROUTES"), dict(routes, policy="RESERVE_BOUND_ONLY")):
                limits["v3ActiveRouteSplit"] = invalid
                commit(*strategies)
                with self.assertRaisesRegex(ValueError, "invalid V3 active route split policy"):
                    joint.audit_shared_search(self.quote)
            limits["v3ActiveRouteSplit"] = routes
            commit(*strategies)
            self.assertEqual(joint.audit_shared_search(self.quote), rows)
        limits["sharedCurveSeeds"] = dict(maxPairs=4, maxProposalsPerPair=8)
        commit(*strategies)
        with self.assertRaisesRegex(ValueError, "invalid shared curve proposal cap"):
            joint.audit_shared_search(self.quote)
        limits["sharedCurveSeeds"]["maxProposalsPerPair"] = 4
        commit(*strategies)
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        shared = dict(scope="SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3",
                      policy="ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND",
                      maxPairs=4, maxProposalsPerPair=4)
        limits["v3ActiveSharedSplit"] = shared
        commit(*strategies)
        with self.assertRaisesRegex(ValueError, "legacy policy claims V3 active shared split"):
            joint.audit_shared_search(self.quote)
        limits["policyVersion"] = "quote-search-policy/207"
        commit(*strategies)
        with self.assertRaisesRegex(ValueError, "invalid shared curve proposal cap"):
            joint.audit_shared_search(self.quote)
        limits["sharedCurveSeeds"]["maxProposalsPerPair"] = 8
        limits["sharedCurveSeeds"]["maxPairs"] = 5
        commit(*strategies)
        with self.assertRaisesRegex(ValueError, "invalid shared curve pair cap"):
            joint.audit_shared_search(self.quote)
        limits["sharedCurveSeeds"]["maxPairs"] = 4
        for direction, kind in enumerate(("EXACT_IN", "EXACT_OUT")):
            self.quote["kind"] = kind
            quality["candidateSearch"]["strategy"] = strategies[direction]
            del limits["v3ActiveSharedSplit"]
            commit(*strategies)
            with self.assertRaisesRegex(ValueError, "invalid V3 active shared split policy"):
                joint.audit_shared_search(self.quote)
            for invalid in (dict(shared, maxPairs=5), dict(shared, maxProposalsPerPair=3),
                            dict(shared, scope="ALL_ROUTES"), dict(shared, policy="RESERVE_BOUND_ONLY")):
                limits["v3ActiveSharedSplit"] = invalid
                commit(*strategies)
                with self.assertRaisesRegex(ValueError, "invalid V3 active shared split policy"):
                    joint.audit_shared_search(self.quote)
            limits["v3ActiveSharedSplit"] = shared
            commit(*strategies)
            self.assertEqual(joint.audit_shared_search(self.quote), rows)
        grid_strategies = ("FORWARD_TOKEN_BEAM_V42", "REVERSE_TOKEN_BEAM_V67")
        connected_strategies = ("FORWARD_TOKEN_BEAM_V43", "REVERSE_TOKEN_BEAM_V68")
        connected = "FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_AND_CONNECTED_INTERMEDIATE"
        shared_strategies = ("FORWARD_TOKEN_BEAM_V44", "REVERSE_TOKEN_BEAM_V69")
        pair_strategies = ("FORWARD_TOKEN_BEAM_V45", "REVERSE_TOKEN_BEAM_V70")
        request_strategies = ("FORWARD_TOKEN_BEAM_V46", "REVERSE_TOKEN_BEAM_V71")
        supplement_strategies = ("FORWARD_TOKEN_BEAM_V47", "REVERSE_TOKEN_BEAM_V72")
        shared_v2 = "FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_CONNECTED_AND_SHARED_V2"
        grid_probes = "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES"
        gross = "KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT"
        priced = "FULL_COST_WHEN_COMPARABLE_WITH_GROSS_AND_SPLIT_FALLBACK"
        for revision, expected, probes, wrong, other in (
            (207, strategies, TAIL_PROBES, grid_strategies, grid_probes),
            (208, grid_strategies, grid_probes, strategies, TAIL_PROBES),
            (209, grid_strategies, grid_probes, strategies, TAIL_PROBES),
            (210, grid_strategies, grid_probes, strategies, TAIL_PROBES),
            (211, connected_strategies, grid_probes, grid_strategies, TAIL_PROBES),
            (212, shared_strategies, grid_probes, connected_strategies, TAIL_PROBES),
            (213, shared_strategies, grid_probes, connected_strategies, TAIL_PROBES),
            (214, shared_strategies, grid_probes, connected_strategies, TAIL_PROBES),
            (215, shared_strategies, grid_probes, pair_strategies, TAIL_PROBES),
            (216, pair_strategies, grid_probes, shared_strategies, TAIL_PROBES),
            (217, pair_strategies, grid_probes, shared_strategies, TAIL_PROBES),
            (218, pair_strategies, grid_probes, request_strategies, TAIL_PROBES),
            (219, request_strategies, grid_probes, pair_strategies, TAIL_PROBES),
            (220, request_strategies, grid_probes, pair_strategies, TAIL_PROBES),
            (221, request_strategies, grid_probes, pair_strategies, TAIL_PROBES),
            (222, request_strategies, grid_probes, pair_strategies, TAIL_PROBES),
            (223, supplement_strategies, grid_probes, request_strategies, TAIL_PROBES),
        ):
            limits["policyVersion"] = f"quote-search-policy/{revision}"
            if revision == 223:
                limits["supplement"] = dict(joint.SUPPLEMENT_LIMITS)
                quality["candidateSearch"]["retainedPaths"] = 2
                quality["candidateSearch"]["supplement"] = {
                    "ran": False, "bfsEdges": 0, "prices": 0, "verifications": 0,
                    "added": 0, "traversalConsumed": 0, "bfsLimitHit": False,
                    "priceLimitHit": False, "verificationLimitHit": False,
                    "candidateLimitHit": False, "deadlineHit": False,
                    "traversalLimitHit": False}
            if revision >= 211:
                limits["minIntermediateDegree"] = 3
            if revision >= 212:
                limits["maxSharedIntegerPlans"] = 4096
                if revision >= 213:
                    limits["exactInSharedTripleRefinement"] = joint.SHARED_TRIPLE_LIMITS
                if revision >= 214:
                    limits["sharedTripleNeighborhood"] = joint.TRIPLE_NEIGHBORHOOD_LIMITS
                if revision >= 215:
                    limits["sharedTripleReserveSeeds"] = joint.TRIPLE_RESERVE_LIMITS
                if revision >= 216:
                    limits["sharedPairReserveSeeds"] = joint.PAIR_RESERVE_LIMITS
                if revision >= 217:
                    limits["sharedV2BranchTripleSeed"] = joint.BRANCH_LIMITS_BY_POLICY[limits["policyVersion"]]
                if revision >= 219:
                    limits.update(joint.REQUEST_BUDGET_LIMITS)
                quality.update(costRanking=dict(version="xone-cost-unavailable-ranking/1",
                                                costAdjustmentApplied=False), allocationSearch={})
                quality["candidateSearch"].update(candidateLimitDropped=1, droppedLabels=0,
                    budgetExhausted=True, poolLimitHit=False, searchWorkLimitHit=False,
                    traversalLimitHit=False, refinementDeadlineHit=False)
            if revision >= 210:
                limits.update(maxFeeProbePaths=32, feeProbePlanDivisor=2, feeProbeTimeDivisor=4,
                              maxIndependentGridParts=32, minIndependentGridEvaluations=3)
                quality["candidateSearch"]["executionFeePruning"] = dict(
                    reason="NO_COMPARABLE_EXECUTION_MODEL", paths=32, pathsLowerBound=False, simulationAttempts=0)
            for direction, kind in enumerate(("EXACT_IN", "EXACT_OUT")):
                self.quote["kind"] = kind
                if revision >= 212:
                    quality["optimalityClaim"] = ("HEURISTIC_WITHIN_SCOPE" if kind == "EXACT_IN"
                                                  else "MINIMUM_RAW_INPUT_WITHIN_EVALUATED_ORDERED_GRID")
                quality["candidateSearch"]["strategy"] = expected[direction]
                limits["candidatePairProbePolicy"] = other
                commit(*expected)
                with self.assertRaisesRegex(ValueError, "candidate pair probe"):
                    joint.audit_shared_search(self.quote)
                limits["candidatePairProbePolicy"] = probes
                limits["finalCandidateRetentionPolicy"] = (connected if revision >= 212 else shared_v2 if revision == 211
                                                            else gross if revision >= 209 else priced)
                commit(*expected)
                with self.assertRaisesRegex(ValueError, "invalid direct retention policy"):
                    joint.audit_shared_search(self.quote)
                limits["finalCandidateRetentionPolicy"] = (shared_v2 if revision >= 212 else connected if revision == 211
                                                            else priced if revision >= 209 else gross)
                quality["candidateSearch"]["strategy"] = wrong[direction]
                commit(*wrong)
                with self.assertRaisesRegex(ValueError, "search policy commitment"):
                    joint.audit_shared_search(self.quote)
                quality["candidateSearch"]["strategy"] = expected[direction]
                commit(*expected)
                self.assertEqual(joint.audit_shared_search(self.quote), rows)
                if revision == 212:
                    limits["exactInSharedTripleRefinement"] = joint.SHARED_TRIPLE_LIMITS
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "legacy policy claims exactInSharedTripleRefinement"):
                        joint.audit_shared_search(self.quote)
                    del limits["exactInSharedTripleRefinement"]
                if revision >= 213:
                    triple = limits.pop("exactInSharedTripleRefinement")
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "exactInSharedTripleRefinement"):
                        joint.audit_shared_search(self.quote)
                    for invalid in (dict(triple, maxOrderAtoms=129), dict(triple, maxProposals=36.0),
                                    dict(triple, maxIntegerPlans=4095), dict(triple, scope="ANY_PATH"),
                                    dict(triple, policy="NEAR_THIRDS_ONLY")):
                        limits["exactInSharedTripleRefinement"] = invalid
                        commit(*expected)
                        with self.assertRaisesRegex(ValueError, "exactInSharedTripleRefinement"):
                            joint.audit_shared_search(self.quote)
                    limits["exactInSharedTripleRefinement"] = triple
                    limits["maxSharedIntegerPlans"] = 4097
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "exactInSharedTripleRefinement"):
                        joint.audit_shared_search(self.quote)
                    limits["maxSharedIntegerPlans"] = 4096
                if revision == 213:
                    limits["sharedTripleNeighborhood"] = joint.TRIPLE_NEIGHBORHOOD_LIMITS
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedTripleNeighborhood"):
                        joint.audit_shared_search(self.quote)
                    del limits["sharedTripleNeighborhood"]
                if revision >= 214:
                    neighborhood = limits.pop("sharedTripleNeighborhood")
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedTripleNeighborhood"):
                        joint.audit_shared_search(self.quote)
                    for key, value in dict(policy="ANY", maxOrderAtoms=129, maxIntegerPlans=4095,
                                           radiusAtoms=3.0, maxProposals=295, exactIn=False, exactOut=1).items():
                        limits["sharedTripleNeighborhood"] = dict(neighborhood, **{key: value})
                        commit(*expected)
                        with self.subTest(field=key), self.assertRaisesRegex(ValueError, "sharedTripleNeighborhood"):
                            joint.audit_shared_search(self.quote)
                    limits["sharedTripleNeighborhood"] = neighborhood
                if revision == 214:
                    limits["sharedTripleReserveSeeds"] = joint.TRIPLE_RESERVE_LIMITS
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedTripleReserveSeeds"):
                        joint.audit_shared_search(self.quote)
                    del limits["sharedTripleReserveSeeds"]
                if revision >= 215:
                    seeds = limits.pop("sharedTripleReserveSeeds")
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedTripleReserveSeeds"):
                        joint.audit_shared_search(self.quote)
                    for key, value in dict(policy="ANY", maxOrderAtoms=129, maxHops=4, maxEstimates=48007,
                                           maxProposals=7, minRemainingEvaluations=6.0, exactIn=1,
                                           exactOut=False, extra=True).items():
                        limits["sharedTripleReserveSeeds"] = dict(seeds, **{key: value})
                        commit(*expected)
                        with self.subTest(field=key), self.assertRaisesRegex(ValueError, "sharedTripleReserveSeeds"):
                            joint.audit_shared_search(self.quote)
                    limits["sharedTripleReserveSeeds"] = seeds
                if revision == 215:
                    limits["sharedPairReserveSeeds"] = joint.PAIR_RESERVE_LIMITS
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedPairReserveSeeds"):
                        joint.audit_shared_search(self.quote)
                    del limits["sharedPairReserveSeeds"]
                if revision >= 216:
                    seeds = limits.pop("sharedPairReserveSeeds")
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedPairReserveSeeds"):
                        joint.audit_shared_search(self.quote)
                    for key, value in dict(policy="ANY", maxOrderAtoms=129, maxHops=4, maxEstimates=763,
                                           maxProposals=7, minRemainingEvaluations=12.0, exactIn=1,
                                           exactOut=False, extra=True).items():
                        limits["sharedPairReserveSeeds"] = dict(seeds, **{key: value})
                        commit(*expected)
                        with self.subTest(field=key), self.assertRaisesRegex(ValueError, "sharedPairReserveSeeds"):
                            joint.audit_shared_search(self.quote)
                    limits["sharedPairReserveSeeds"] = seeds
                if revision == 216:
                    limits["sharedV2BranchTripleSeed"] = joint.BRANCH_TRIPLE_LIMITS
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedV2BranchTripleSeed"):
                        joint.audit_shared_search(self.quote)
                    del limits["sharedV2BranchTripleSeed"]
                if revision >= 217:
                    seed = limits.pop("sharedV2BranchTripleSeed")
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedV2BranchTripleSeed"):
                        joint.audit_shared_search(self.quote)
                    for key, value in dict(maxAtoms=129, maxBranchHops=3, maxEstimates=8002,
                                           maxProposals=True, maxExactOutAtoms=513,
                                           maxExactOutEstimates=130305.0, extra=True).items():
                        limits["sharedV2BranchTripleSeed"] = dict(seed, **{key: value})
                        commit(*expected)
                        with self.subTest(field=key), self.assertRaisesRegex(ValueError, "sharedV2BranchTripleSeed"):
                            joint.audit_shared_search(self.quote)
                    limits["sharedV2BranchTripleSeed"] = (joint.BRANCH_TRIPLE_LIMITS if revision >= 218
                                                          else joint.BRANCH_OUTPUT_LIMITS)
                    commit(*expected)
                    with self.assertRaisesRegex(ValueError, "sharedV2BranchTripleSeed"):
                        joint.audit_shared_search(self.quote)
                    limits["sharedV2BranchTripleSeed"] = seed
                if revision >= 218:
                    limits["singleRouteCostSeedOrder"] = joint.NET_SEED_ORDER
                    for splits, plans in ((1, 4), (2, 5), (1, 3), (2, 4), (3, 16), (1, 17),
                                          (True, 4), (1, 4.0), (1, "4")):
                        limits.update(maxSplits=splits, evmCandidateCostMaxPlans=plans)
                        commit(*expected)
                        if revision >= 219 and type(splits) is type(plans) is int and (splits, plans) in ((1, 4), (2, 5)):
                            self.assertEqual(joint.audit_shared_search(self.quote), rows)
                        else:
                            with self.assertRaisesRegex(ValueError, "invalid fee seed order"):
                                joint.audit_shared_search(self.quote)
                    limits["singleRouteCostSeedOrder"] = joint.GROSS_SEED_ORDER
                    del limits["maxSplits"], limits["evmCandidateCostMaxPlans"]
                    for key, value in joint.REQUEST_BUDGET_LIMITS.items():
                        for invalid in (None, "INVALID", value if revision == 218 else ""):
                            if invalid == "":
                                del limits[key]
                            else:
                                limits[key] = invalid
                            commit(*expected)
                            with self.assertRaisesRegex(ValueError, key):
                                joint.audit_shared_search(self.quote)
                        if revision == 218:
                            del limits[key]
                        else:
                            limits[key] = value
        limits["policyVersion"] = "quote-search-policy/223"
        self.quote["kind"] = "EXACT_IN"
        quality["optimalityClaim"] = "HEURISTIC_WITHIN_SCOPE"
        quality["candidateSearch"]["strategy"] = request_strategies[0]
        commit(*request_strategies)
        with self.assertRaisesRegex(ValueError, "search policy commitment"):
            joint.audit_shared_search(self.quote)
        quality["candidateSearch"]["strategy"] = supplement_strategies[0]
        commit(*supplement_strategies)
        self.assertEqual(joint.audit_shared_search(self.quote), rows)
        limits["policyVersion"] = "quote-search-policy/222"
        limits.pop("supplement", None)
        quality["candidateSearch"].pop("supplement", None)
        quality["candidateSearch"]["strategy"] = supplement_strategies[0]
        commit(*supplement_strategies)
        with self.assertRaisesRegex(ValueError, "search policy commitment"):
            joint.audit_shared_search(self.quote)
        del limits["finalCandidateRetentionPolicy"]
        commit(*request_strategies)
        with self.assertRaisesRegex(ValueError, "invalid direct retention policy"):
            joint.audit_shared_search(self.quote)

    def test_single_view_attempts_bounded_even_without_refresh_or_when_reused(self):
        limits = dict(policyVersion=joint.REQUEST_BUDGET_POLICY, evmCandidateCostMaxPlans=3)
        quality = {}
        quote = dict(chainKey="evm:1", searchPolicyLimits=limits, quality=quality)
        reused = dict(previousSimulationPlans=1, simulationPlans=1, previousOpTemplates=0,
                      opTemplates=0, reused=True)
        for fields in ({}, dict(requestAttempts=reused)):
            valid = dict(simulationAttempts=1, sharedSimulationAttempts=2,
                         preSignatureFeeReserves=dict(attemptedPlans=3), **fields)
            quality["costRanking"] = valid
            joint.audit_request_attempts(quote)
            for patch in (dict(sharedSimulationAttempts=3), dict(simulationAttempts=2),
                          dict(sharedSimulationAttempts=False), dict(simulationAttempts=None),
                          dict(preSignatureFeeReserves=dict(attemptedPlans=4))):
                quality["costRanking"] = dict(valid, **patch)
                with self.subTest(fields=fields, patch=patch), self.assertRaises(ValueError):
                    joint.audit_request_attempts(quote)
        limits["policyVersion"] = joint.BRANCH_OUTPUT_POLICY
        quality["costRanking"] = dict(simulationAttempts=4)
        joint.audit_request_attempts(quote)

    def test_request_attempts_count_refresh_and_cached_views_separately(self):
        limits = dict(policyVersion=joint.REQUEST_BUDGET_POLICY, evmCandidateCostMaxPlans=4,
                      solanaCandidateCostMaxPlans=2)
        valid = dict(previousSimulationPlans=2, simulationPlans=4, previousOpTemplates=1,
                     opTemplates=4, reused=False)
        ranking = dict(simulationAttempts=1, sharedSimulationAttempts=1, requestAttempts=valid,
                       preSignatureFeeReserves=dict(attemptedPlans=3))
        quote = dict(chainKey="evm:1", searchPolicyLimits=limits, quality=dict(costRanking=ranking))
        joint.audit_request_attempts(quote)
        for patch in (dict(reused=True), dict(reused=0), dict(extra=0), dict(previousSimulationPlans=True),
                      dict(previousSimulationPlans=3, simulationPlans=5), dict(simulationPlans=3),
                      dict(previousOpTemplates=2, opTemplates=5), dict(opTemplates=3),
                      dict(previousSimulationPlans=0, previousOpTemplates=0, simulationPlans=2, opTemplates=3)):
            ranking["requestAttempts"] = dict(valid, **patch)
            with self.subTest(patch=patch), self.assertRaises(ValueError):
                joint.audit_request_attempts(quote)
        ranking["requestAttempts"] = dict(valid, reused=True, simulationPlans=2, opTemplates=1)
        joint.audit_request_attempts(quote)
        quote["chainKey"] = "solana:mainnet"
        del ranking["preSignatureFeeReserves"]
        del ranking["simulationAttempts"]
        ranking["requestAttempts"] = dict(valid, previousOpTemplates=0, opTemplates=0, simulationPlans=3)
        with self.assertRaises(ValueError):
            joint.audit_request_attempts(quote)
        ranking["requestAttempts"].update(previousSimulationPlans=1, simulationPlans=2)
        joint.audit_request_attempts(quote)
        limits["policyVersion"] = joint.BRANCH_OUTPUT_POLICY
        with self.assertRaisesRegex(ValueError, "requestAttempts"):
            joint.audit_request_attempts(quote)

    def test_candidate_cuts_must_match_disclosure_even_for_estimates(self):
        limits = dict(joint.BOUNDED_SEARCH_LIMITS, policyVersion=joint.SHARED_V2_RETENTION_POLICY,
                      minIntermediateDegree=3)
        search = dict(candidateLimitDropped=0, droppedLabels=0, poolLimitHit=False,
                      traversalLimitHit=False, searchWorkLimitHit=False, refinementDeadlineHit=False,
                      executionFeePruning=dict(paths=0, pathsLowerBound=False, reason="NOT_PROBED"))
        for counter in ("candidateLimitDropped", "droppedLabels"):
            candidate = dict(search, budgetExhausted=True, **{counter: 1})
            quality = dict(candidateSearch=candidate, budgetReasons=["CANDIDATE_LIMIT"],
                           budgetExhausted=True, optimalityClaim="HEURISTIC_WITHIN_SCOPE")
            quote = dict(kind="EXACT_OUT", searchPolicyLimits=limits, quality=quality,
                         estimateOnly=True, verification=self.quote["verification"])
            joint.audit_bounded_search(quote)
            for invalid in (dict(quality, budgetReasons=[], budgetExhausted=False),
                            dict(quality, budgetReasons=["ALLOCATION_LIMIT"]),
                            dict(quality, budgetExhausted=False),
                            dict(quality, candidateSearch=dict(candidate, budgetExhausted=False)),
                            dict(quality, candidateSearch=dict(candidate, **{counter: True})),
                            dict(quality, optimalityClaim="GLOBAL_OPTIMUM")):
                with self.subTest(counter=counter, quality=invalid), self.assertRaises(ValueError):
                    joint.audit_bounded_search(dict(quote, quality=invalid))

            # Exercise the ordinary estimate entry point without a shared-search record.
            estimate = dict(self.quote, searchPolicyLimits=limits, estimateOnly=True)
            estimate["quality"].update(quality, budgetReasons=[], budgetExhausted=False)
            with self.assertRaisesRegex(ValueError, "candidate reason mismatch"):
                joint.quote_quality(self.request, estimate, self.rule, 1100)

    def test_allocation_or_traversal_cut_does_not_imply_candidate_pruning(self):
        search = dict(candidateLimitDropped=0, droppedLabels=0, poolLimitHit=False,
                      traversalLimitHit=False, searchWorkLimitHit=False, refinementDeadlineHit=False,
                      budgetExhausted=False)
        quality = dict(candidateSearch=search, budgetReasons=["ALLOCATION_LIMIT", "TRAVERSAL_LIMIT"],
                       traversalBudget=dict(budgetExhausted=True), budgetExhausted=True,
                       optimalityClaim="MINIMUM_RAW_INPUT_WITHIN_EVALUATED_ALLOCATIONS")
        quality.update(costRanking=dict(costAdjustmentApplied=False), allocationSearch=dict(offGridEvaluations=2))
        quote = dict(kind="EXACT_OUT", quality=quality, verification=self.quote["verification"])
        joint.audit_candidate_budget(quote)
        quality["budgetReasons"].append("CANDIDATE_LIMIT")
        with self.assertRaisesRegex(ValueError, "candidate reason mismatch"):
            joint.audit_candidate_budget(quote)
        quality["budgetReasons"].pop()
        search.update(traversalLimitHit=True, budgetExhausted=True)
        joint.audit_candidate_budget(quote)
        with self.assertRaisesRegex(ValueError, "estimate optimality"):
            joint.audit_candidate_budget(dict(quote, estimateOnly=True))

    def test_optimality_claim_tracks_fee_verification_and_route_selection(self):
        raw = "MINIMUM_RAW_INPUT_WITHIN_EVALUATED_ORDERED_GRID"
        local = "LOCAL_EXECUTION_FEE_OBJECTIVE_WITHIN_EVALUATED_ALLOCATIONS"
        arbitrum = "ARBITRUM_ESTIMATED_FEE_OBJECTIVE_WITHIN_EVALUATED_ALLOCATIONS"
        fee_verified = "FEE_RANKED_INDEPENDENTLY_VERIFIED_CANDIDATES"
        gross_verified = "GROSS_RANKED_INDEPENDENTLY_VERIFIED_CANDIDATES"
        for priced, verified, shared, promoted, claim in (
                (False, False, False, False, raw), (False, True, False, False, raw),
                (True, False, False, False, local), (True, True, False, True, fee_verified),
                (False, True, False, True, gross_verified), (False, True, True, False, gross_verified),
                (True, False, True, False, local), (True, True, True, False, arbitrum)):
            completeness = "LOCAL_EVM_WITH_ARBITRUM_L1_ESTIMATE" if claim == arbitrum else "LOCAL_EVM_ONLY"
            quality = dict(optimalityClaim=claim, allocationSearch={},
                           costRanking=dict(costAdjustmentApplied=priced, chainFeeCompleteness=completeness))
            quote = dict(kind="EXACT_OUT", quality=quality,
                         verification=dict(level="VERIFIED" if verified else "INDICATIVE", success=verified),
                         costs=dict(quoteRankingApplied=priced, chainFeeCompleteness=completeness))
            if priced:
                quote["costs"]["rankingObjective"] = {"feeAtoms": "7"}
                if not shared:
                    quality["allocationSearch"]["offGridEvaluations"] = 2
            if verified:
                quality["verifiedExecutionSearch"] = {}
            if promoted:
                quality["primaryOrderedPlan"] = {"planHash": "original"}
            if shared:
                quote["executionSelectionHash"] = "shared"
            joint.audit_optimality_claim(quote)
            for alternate in {raw, local, arbitrum, fee_verified, gross_verified} - {claim}:
                with self.subTest(claim=claim, alternate=alternate), self.assertRaises(ValueError):
                    joint.audit_optimality_claim(dict(quote, quality=dict(quality, optimalityClaim=alternate)))
            if promoted or (shared and not priced):
                with self.assertRaisesRegex(ValueError, "independent candidate verification"):
                    joint.audit_optimality_claim(dict(quote, verification=self.quote["verification"]))
            with self.assertRaisesRegex(ValueError, "fee ranking"):
                joint.audit_optimality_claim(dict(quote, costs=dict(quote["costs"], quoteRankingApplied=not priced)))

    def test_bounded_fee_probe_disclosure(self):
        limits = dict(policyVersion="quote-search-policy/210", maxFeeProbePaths=32,
                      feeProbePlanDivisor=2, feeProbeTimeDivisor=4,
                      maxIndependentGridParts=32, minIndependentGridEvaluations=3)
        probe = dict(reason="PROBE_PATH_LIMIT", paths=33, pathsLowerBound=True, simulationAttempts=0)
        quality = dict(candidateSearch=dict(executionFeePruning=probe), budgetExhausted=True,
                       budgetReasons=["FEE_PROBE_PATH_LIMIT"])
        quote = dict(searchPolicyLimits=limits, quality=quality)
        joint.audit_bounded_search(quote)
        for version in range(211, 223):
            for invalid in (None, 2, 3.0, True):
                newer = dict(limits, policyVersion=f"quote-search-policy/{version}")
                if invalid is not None:
                    newer["minIntermediateDegree"] = invalid
                with self.subTest(version=version, degree=invalid), self.assertRaisesRegex(ValueError, "minIntermediateDegree"):
                    joint.audit_bounded_search(dict(quote, searchPolicyLimits=newer))
        with self.assertRaisesRegex(ValueError, "minIntermediateDegree"):
            joint.audit_bounded_search(dict(quote, searchPolicyLimits=dict(limits, minIntermediateDegree=3)))
        for mutation in (dict(paths=32), dict(paths=34), dict(paths=33.0), dict(pathsLowerBound=False),
                         dict(pathsLowerBound=1), dict(simulationAttempts=33), dict(simulationAttempts=False),
                         dict(reason="NO_COMPARABLE_EXECUTION_MODEL")):
            quality["candidateSearch"]["executionFeePruning"] = {**probe, **mutation}
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                joint.audit_bounded_search(quote)
        quality["candidateSearch"]["executionFeePruning"] = probe
        quality["budgetReasons"] = []
        quality["budgetExhausted"] = False
        with self.assertRaisesRegex(ValueError, "budget mismatch"):
            joint.audit_bounded_search(quote)
        probe["reason"] = "NO_COMPARABLE_EXECUTION_MODEL"
        joint.audit_bounded_search(quote)
        for key in limits.keys() - {"policyVersion"}:
            for version in (209, 210):
                changed = dict(policyVersion=f"quote-search-policy/{version}", **{key: limits[key]})
                if version == 210:
                    changed = {k: v for k, v in limits.items() if k != key}
                with self.subTest(key=key, version=version), self.assertRaisesRegex(ValueError, key):
                    joint.audit_bounded_search(dict(quote, searchPolicyLimits=changed))

    def test_verified_alternate_on_large_graph_without_published_paths(self):
        request = dict(chainKey="evm:1", caller="alice", recipient="bob", sellToken="A", buyToken="B",
                       sellAmount="71", kind="EXACT_IN", verification="VERIFIED")
        plan, basis, view = "1" * 64, "2" * 64, "3" * 64
        protocol, adapter = "uniswap-v2-complete", "v2"
        steps = [dict(edges=[dict(pool_id=pool, protocol=protocol, zero_for_one=True, to=token)],
                      amountIn=debit, amountOut=credit, inputFromSteps=parents, poolStateFromSteps=[])
                 for pool, token, debit, credit, parents in [
                     ("one", "M", "71", "80", []), ("two", "B", "45", "21", [0]), ("three", "B", "35", "10", [0])]]
        candidate = dict(steps=steps, sellAmount="71", buyAmount="31")
        commitment = joint.digest(["xone-shared-v2-prefix/3", basis, candidate])
        choice = dict(kind="SHARED_PREFIX", basisPlanHash=plan, sharedBasisPlanHash=basis, candidateHash=commitment,
                      input="71", output="31", objectiveAtoms="31", maxSellAmount="71", minBuyAmount="30",
                      executionBlockHash="execution", scope="GROSS_AMOUNTS", steps=steps)
        selection = choice["selectionHash"] = joint.digest(choice)
        alt = dict(flow="sharedPrefix", basisPlanHash=basis, candidateHash=commitment,
                   candidate=candidate, executionSupported=None)
        quality = self.quote["quality"]
        quality.update(sharedPrefix=dict(candidateHash="other"), sharedExecutionCandidates=[alt],
                       sharedBasis=dict(planHash=plan), costRanking=dict(executionSelection=choice, costAdjustmentApplied=False))
        quality["retainedAllocationScope"].update(pathCount=17)
        quality["candidateSearch"].update(maxCandidates=20, strategy="FORWARD_TOKEN_BEAM_V36")
        costs = dict(executionSelectionHash=selection, quoteRankingApplied=False)
        hops = [dict(routeIndex=i, hopIndex=0, poolId=pool, protocol=protocol, adapterVersion=adapter,
                     protocolViewId=view) for i, pool in enumerate(("one", "two", "three"))]
        bound = dict(planHash=plan, requestHash="request", quoteViewId="view", consumedIn="71", grossBuyAmount="31",
                     minBuyAmount="30", refund="0", executionSelectionHash=selection)
        binding = dict(**bound, chainKey="evm:1", caller="alice", recipient="bob", sellToken="A", buyToken="B",
                       version="xone-execution-binding/1", mode="EXACT_IN", maxSellAmount=None, expiresAtMs=1800,
                       steps=hops, touchedPoolIds=["one", "two", "three"], allowedProtocols=[protocol],
                       routesHash=joint.digest(steps), costsHash=joint.digest(costs))
        identity = dict(plan_hash=plan, request_hash="request", expires=1800, execution_binding_hash=joint.digest(binding),
                        execution_selection_hash=selection, verified_execution_block_hash="execution",
                        verified_evm_evidence_id="proof")
        reference = self.quote["snapshotRef"]
        reference["block"]["chain_key"] = "evm:1"
        quote = dict(**bound, chainKey="evm:1", kind="EXACT_IN", sellAmount="71", quality=quality,
                     routes=steps, routeKind="SHARED_PREFIX", snapshotRef=reference, costs=costs,
                     protocolViewIds={protocol + "@" + adapter: view}, validity=dict(expiresAtMs=1800),
                     searchPolicyLimits=dict(policyVersion="quote-search-policy/193", candidatePairProbePolicy=LEGACY_PROBES),
                     executionBinding=binding, executionBindingHash=joint.digest(binding), quoteId=joint.digest(identity),
                     verification=dict(level="VERIFIED", success=True, executionSelectionHash=selection, planHash=plan,
                                       executionContextBlockHash="execution", evidenceId="proof"))
        quote["economicPolicyHash"] = "a" * 64
        quote["searchPolicyHash"] = joint.digest(dict(version="quote-search-policy/193",
            limits=quote["searchPolicyLimits"], economicPolicyHash="a" * 64,
            exactInStrategy="FORWARD_TOKEN_BEAM_V36", exactOutStrategy="REVERSE_TOKEN_BEAM_V61"))
        sample = joint.quote_quality(request, quote, self.rule, 1200)
        self.assertEqual(sample["sharedRetainedEdgeMembership"], "UNAVAILABLE_PATHS_NOT_PUBLISHED")
        self.assertIsNone(sample["singleRouteImprovementAtoms"])
        for key, value in (("mode", "EXACT_OUT"), ("expiresAtMs", 1900), ("maxSellAmount", "80"),
                           ("steps", []), ("allowedProtocols", []), ("touchedPoolIds", [])):
            changed = dict(binding, **{key: value})
            changed_hash = joint.digest(changed)
            altered = dict(quote, executionBinding=changed, executionBindingHash=changed_hash,
                           quoteId=joint.digest(dict(identity, execution_binding_hash=changed_hash)))
            with self.subTest(key=key), self.assertRaises(ValueError):
                joint.quote_quality(request, altered, self.rule, 1200)
        alt["executionSupported"] = False
        with self.assertRaises(ValueError):
            joint.quote_quality(request, quote, self.rule, 1200)
        alt["executionSupported"] = None
        quality["retainedAllocationScope"]["pathCount"] = 16
        with self.assertRaises(ValueError):
            joint.quote_quality(request, quote, self.rule, 1200)

    def test_shared_step_dependencies_and_physical_balances(self):
        def step(pool, to, amount, result, origins, prior):
            return dict(edges=[dict(pool_id=pool, to=to)], amountIn=str(amount), amountOut=str(result),
                        inputFromSteps=origins, poolStateFromSteps=prior)

        steps = [step("one", "mid", 71, 80, [], []), step("two", "mint-b", 45, 21, [0], []),
                 step("two", "mint-b", 35, 10, [0], [1])]
        path = steps[0]["edges"] + steps[1]["edges"]
        self.assertEqual(joint.shared_settlement(self.request, steps, [path], "SHARED_PREFIX"), (71, 31))
        for change in ({"amountIn": "36"}, {"amountIn": "34"}, {"poolStateFromSteps": []},
                       {"inputFromSteps": []}, {"inputFromSteps": [2]}, {"poolStateFromSteps": [0]}):
            with self.subTest(change=change), self.assertRaises(ValueError):
                modified = steps[:2] + [{**steps[2], **change}]
                joint.shared_settlement(self.request, modified, [path], "SHARED_PREFIX")
        self.assertIsNone(joint.oracle_gap({"request": self.request, "v2OracleSnapshot": {}},
                                          {"scopeBinding": {}, "sharedRouteKind": "SHARED_PREFIX"}))

    def test_retained_grid_validates_atomic_parts_and_paired_orca_paths(self):
        self.quote["buyAmount"] = "3"
        scope = self.quote["quality"]["retainedAllocationScope"]
        with self.assertRaisesRegex(ValueError, "retained grid repeats atomic boundaries"):
            joint.scope_binding(self.quote)
        scope["gridParts"] = 3
        self.paths[0][0]["orca_two_hop"] = True
        scope["pathOrderSha256"] = joint.retained_path_binding(self.paths)
        self.assertEqual(joint.scope_binding(self.quote)["retainedAllocationScope"], scope)
        self.paths[0][0]["orca_two_hop"] = False
        with self.assertRaisesRegex(ValueError, "invalid Orca two-hop edge marker"):
            joint.retained_path_binding(self.paths)

    def test_deferred_paths_are_in_scope_but_not_independent_candidate_budget(self):
        quote = copy.deepcopy(self.quote)
        edge_a = {"pool_id": "pool-a", "protocol": "uniswap-v2", "zero_for_one": True, "to": "mint-m"}
        edge_b = {"pool_id": "pool-b", "protocol": "uniswap-v2", "zero_for_one": True, "to": "mint-b"}
        paths = [[edge_a], [edge_b]]
        quote["routes"] = [
            {"amount_in": "35", "amount_out": "17", "target_output": "15", "edges": [edge_a]},
            {"amount_in": "36", "amount_out": "18", "target_output": "16", "edges": [edge_b]},
        ]
        scope = quote["quality"]["retainedAllocationScope"]
        scope.update(pathCount=2, maxSplits=2, deferredPathCount=1,
                     pathOrderSha256=joint.retained_path_binding(paths))
        quote["quality"]["retainedAllocationV2PoolStateSha256"] = "a" * 64
        quote["quality"]["retainedAllocationPaths"] = paths
        sample = joint.quote_quality(self.request, quote, self.rule, 1200)
        self.assertEqual(sample["retainedAllocationPaths"], paths)
        self.assertEqual(sample["scopeBinding"]["retainedAllocationScope"]["deferredPathCount"], 1)
        self.assertEqual(sample["allocationOnGrid"], True)
        self.assertIsNone(joint.oracle_gap({"request": self.request, "oracles": [{
            "snapshotRef": sample["snapshotRef"], "scopeSha256": sample["scopeSha256"],
            "requestSha256": joint.digest(self.request), "basis": "raw", "bestAtoms": "1",
            "evidenceSha256": "f" * 64, "retainedPaths": paths}]}, sample))

        # The ordinary candidate budget is one path. A deferred path may make
        # the retained list longer without raising that search limit.
        quote["quality"]["candidateSearch"]["maxCandidates"] = 1
        joint.scope_binding(quote)
        mutant = copy.deepcopy(quote)
        mutant["quality"]["candidateSearch"].update(maxCandidates=2, retainedPaths=2)
        with self.assertRaisesRegex(ValueError, "ordinary candidates"):
            joint.scope_binding(mutant)

        # Removing the deferred path while leaving the selected route in the
        # quote must be rejected as a retained-path scope violation.
        reduced = copy.deepcopy(quote)
        reduced_paths = [paths[0]]
        reduced["quality"]["retainedAllocationPaths"] = reduced_paths
        reduced_scope = reduced["quality"]["retainedAllocationScope"]
        reduced_scope.update(pathCount=1, maxSplits=1, deferredPathCount=0,
                             pathOrderSha256=joint.retained_path_binding(reduced_paths))
        reduced_scope.pop("deferredPathCount", None)
        with self.assertRaisesRegex(ValueError, "retained path scope"):
            joint.quote_quality(self.request, reduced, self.rule, 1200)

    def test_deferred_path_count_zero_or_all_paths_is_rejected(self):
        scope = self.quote["quality"]["retainedAllocationScope"]
        scope.update(pathCount=2, maxSplits=1, deferredPathCount=2,
                     pathOrderSha256=joint.retained_path_binding([self.paths[0], self.paths[0]]))
        with self.assertRaisesRegex(ValueError, "invalid deferred path count"):
            joint.scope_binding(self.quote)
        scope["deferredPathCount"] = 0
        with self.assertRaisesRegex(ValueError, "invalid deferred path count"):
            joint.scope_binding(self.quote)

    def test_oracle_binds_request_scope_and_complete_reference(self):
        quality = joint.quote_quality(self.request, self.quote, self.rule, 1200)
        oracle = {"snapshotRef": self.quote["snapshotRef"], "scopeSha256": quality["scopeSha256"],
                  "requestSha256": joint.digest(self.request), "basis": "raw", "bestAtoms": "67",
                  "evidenceSha256": "f" * 64, "retainedPaths": self.paths}
        case = {"request": self.request, "oracles": [oracle]}
        sample = {**quality, "oracle": joint.oracle_gap(case, quality), "outcome": "served",
                  "latencyMs": 15, "elapsedMs": 15}
        self.assertEqual(sample["oracle"]["gapAtoms"], "4")
        self.assertEqual(sample["singleRouteImprovementAtoms"], "2")
        self.assertTrue(joint.measure_case([sample], self.rule)["passed"])
        changed_path = [[{**self.paths[0][0], "zero_for_one": False}]]
        case["oracles"] = [{**oracle, "retainedPaths": changed_path}]
        with self.assertRaisesRegex(ValueError, "retained paths do not match"):
            joint.oracle_gap(case, quality)
        case["oracles"] = [{**oracle, "scopeSha256": "e" * 64}]
        self.assertIsNone(joint.oracle_gap(case, quality))
        self.assertFalse(joint.measure_case([{**sample, "oracle": None}], self.rule)["passed"])

        self.quote["quality"].pop("retainedAllocationScope")
        legacy = joint.quote_quality(self.request, self.quote, self.rule, 1200)
        self.assertIsNone(legacy["scopeSha256"])
        self.assertIsNone(joint.oracle_gap({"request": self.request, "oracles": [oracle]}, legacy))

    def test_rejects_mismatched_amounts_downgrades_and_stale_snapshots(self):
        with self.assertRaisesRegex(ValueError, "downgraded"):
            joint.quote_quality({**self.request, "verification": "VERIFIED"}, self.quote, self.rule, 1200)
        with self.assertRaisesRegex(ValueError, "age limit"):
            joint.quote_quality(self.request, self.quote, self.rule, 1501)
        with self.assertRaisesRegex(ValueError, "budget does not balance"):
            joint.quote_quality(self.request, {**self.quote, "unusedInputBudget": "20"}, self.rule, 1200)
        with self.assertRaisesRegex(ValueError, "below canonical_epoch"):
            higher = {**self.rule, "snapshot_floor": {"canonical_epoch": 5}}
            joint.quote_quality(self.request, self.quote, higher, 1200)

    def test_fee_baseline_compares_the_same_evaluated_objective(self):
        optimizer = {"objective": "MINIMUM_INPUT_PLUS_CANDIDATE_COST", "signed_objective_token_units": "81",
                     "selected_cost_token_units": "10",
                     "best_single_route": {"signed_objective_token_units": "88"}}
        self.quote["quality"]["costRanking"] = {"costAdjustmentApplied": True, "priceBookHash": "book",
            "publicationRevision": 7, "optimizer": optimizer, "scope": "LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY",
            "authority": "PROVIDED_LOCAL_STATE_AND_CONFIGURED_ORACLE_QUORUM"}
        self.quote["costs"] = {"chainFeeCompleteness": "LOCAL_EVM_ONLY", "rankingObjective": {
            "token": "mint-a", "feeAtoms": "10", "signedAmountAtoms": "81", "chainFeeCompleteness": "LOCAL_EVM_ONLY"}}
        sample = joint.quote_quality(self.request, self.quote, self.rule, 1200)
        self.assertEqual(sample["singleRouteBaselineBasis"], "evaluated-execution-fee")
        self.assertEqual(sample["singleRouteImprovementAtoms"], "7")
        self.assertIsNone(sample["netAtoms"])
        oracle = {"snapshotRef": sample["snapshotRef"], "scopeSha256": sample["scopeSha256"],
            "requestSha256": joint.digest(self.request), "basis": "evaluated-execution-fee", "bestAtoms": "79",
            "evidenceSha256": "a" * 64, "retainedPaths": self.paths}
        self.assertEqual(joint.oracle_gap({"request": self.request, "oracles": [oracle]}, sample)["gapAtoms"], "2")
        self.assertIsNone(joint.oracle_gap({"request": self.request, "oracles": [{**oracle, "basis": "net"}]}, sample))
        self.quote["costs"]["rankingObjective"]["feeAtoms"] = "11"
        with self.assertRaisesRegex(ValueError, "does not reconcile"):
            joint.quote_quality(self.request, self.quote, self.rule, 1200)
        self.quote["costs"]["rankingObjective"]["feeAtoms"] = "10"
        optimizer["best_single_route"]["signed_objective_token_units"] = "80"
        with self.assertRaisesRegex(ValueError, "worse than its evaluated"):
            joint.quote_quality(self.request, self.quote, self.rule, 1200)

    def test_shared_single_uses_signed_final_improvement_and_reconciles_evidence(self):
        for exact in (False, True):
            kind = "EXACT_OUT" if exact else "EXACT_IN"
            side, token = ("sell", "A") if exact else ("buy", "B")
            request = dict(chainKey="evm:1", sellToken="A", buyToken="B", caller="alice", recipient="bob",
                           slippageBps=50, kind=kind, **(dict(buyAmount="80", maxSellAmount="90")
                                                       if exact else dict(sellAmount="70")))
            pool = "0x" + "a" * 40
            edge = dict(pool_id=pool, protocol="uniswap-v2-complete", to="B", zero_for_one=True)
            path = dict(edges=[edge], tokens=["A", "B"], amount_in="70", amount_out="80")
            allocation = (dict(routes=[path], required_input="70", target_output="80", input_budget="90", unused_input_budget="20")
                          if exact else dict(routes=[dict(path=path, amount_in="70", amount_out="80")],
                                             sell_amount="70", gross_buy_amount="80", refund="0"))
            context = dict(chain_key="evm:1", caller="alice", recipient="bob", sell_token="A", buy_token="B",
                           slippage_bps=50, deadline_ms=1500)
            plan = dict(context=context, snapshot=self.quote["snapshotRef"], allocation=allocation,
                        economic_policy_hash="policy", min_buy_amount="80" if exact else "79")
            if exact:
                plan["max_sell_amount"] = "71"
            plan_id = plan["plan_hash"] = joint.digest(plan)
            price = dict(nativeAtoms="2", tokenAtoms="3", token=token)
            binding = "b" * 64
            economics = dict(actualInput="70", actualOutput="80", bindingHash=binding, feePayer="alice",
                             recipient="bob", payerNetNativeDebit="3", priceBookHash="prices", valuationTimestampMs=900,
                             **{side + "Price": price, side + "TokenFee": "5"})
            balances = dict(caller_sell_before="75", caller_sell_after="5",
                            recipient_buy_before="2", recipient_buy_after="82")
            native = dict(caller_before="13", caller_after="10", effective_gas_price="1", execution_fee="3")
            outcome = dict(balances=balances, matches_plan=True, execution=dict(status="SUCCESS", gas_used=3),
                           native_fees=native, refund="0", actual_input_consumed="70", actual_buy_amount="80",
                           observations=[dict(phase="getPair(address,address)", output="0x" + "0"*24 + pool[2:])])
            source = dict(bundleHash="bundle", workerHash="worker", priceBookHash="prices")
            costs = dict(transactionEconomics=economics, payerNetNativeDebit="3", gasNative="3",
                         chainFeeCompleteness="LOCAL_EVM_ONLY", bindingHash=binding)
            execution = dict(bindingHash=binding, verification=dict(success=True), outcome=outcome,
                             authority="PROVIDED_LOCAL_STATE",
                             costs=costs, quoteKind=kind, bundleHash="bundle", workerHash="worker",
                             transaction={"from": "alice", "chain_key": "evm:1",
                                          "data": "0x8803dbee" if exact else "0x38ed1739"})
            choice = dict(scope="LOCAL_EVM_EXECUTION_FEES", priceBookHash="prices", publicationRevision=1)
            baseline = dict(pools=[pool], cost_token_units="5", signed_objective_token_units="75",
                            selected_improvement_token_units="8")
            ranking = dict(executionSelection=choice, scope="LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY",
                           candidateExecutions={plan_id: execution},
                           optimizer=dict(best_single_route=baseline))
            quote = dict(kind=kind, quoteViewId="view", requestHash="request", executionSelectionHash="choice",
                         quality=dict(costRanking=ranking, retainedAllocationPaths=[[edge]]),
                         snapshotRef=plan["snapshot"], economicPolicyHash="policy", validity=dict(expiresAtMs=1500),
                         costs=dict(sourceEvidence=source, transactionEconomics=economics, chainFeeCompleteness="LOCAL_EVM_ONLY"),
                         searchPolicyLimits=dict(policyVersion="quote-search-policy/195"))
            selected = "78" if exact else "72"
            with self.assertRaisesRegex(ValueError, "missing shared comparison"):
                joint.shared_single_improvement(request, quote, selected)
            comparison = dict(scope="EVALUATED_LOCAL_EVM_SINGLE_ROUTES", mode=kind, quoteViewId="view",
                              requestHash="request", selectionHash="choice", token=token, priceBookHash="prices",
                              publicationRevision=1, singlePlanHash=plan_id, singlePlan=plan, singleBindingHash=binding,
                              singleExecutionHash=joint.digest(execution), pools=[pool], input="70", output="80",
                              feeAtoms="5", objectiveAtoms="75", selectedObjectiveAtoms=selected, improvementAtoms="-3")
            quote["quality"]["sharedSingleRouteComparison"] = comparison
            comparison["comparisonHash"] = source["sharedSingleRouteComparisonHash"] = joint.digest(comparison)
            self.assertEqual(joint.shared_single_improvement(request, quote, selected), -3)
            for key, value in (("improvementAtoms", "8"), ("singleExecutionHash", "a"*64),
                               ("singlePlanHash", "b"*64), ("selectionHash", "other"), ("feeAtoms", "4")):
                changed = copy.deepcopy(quote)
                row = changed["quality"]["sharedSingleRouteComparison"]
                row[key] = value
                del row["comparisonHash"]
                row["comparisonHash"] = changed["costs"]["sourceEvidence"]["sharedSingleRouteComparisonHash"] = joint.digest(row)
                with self.assertRaises(ValueError):
                    joint.shared_single_improvement(request, changed, selected)
            better = copy.deepcopy(execution)
            better["outcome"]["balances"]["caller_sell_after" if exact else "recipient_buy_after"] = "6" if exact else "83"
            better["outcome"]["actual_input_consumed" if exact else "actual_buy_amount"] = "69" if exact else "81"
            better["costs"]["transactionEconomics"]["actualInput" if exact else "actualOutput"] = "69" if exact else "81"
            ranking["candidateExecutions"]["another"] = better
            with self.assertRaisesRegex(ValueError, "wrong evaluated single-route baseline"):
                joint.shared_single_improvement(request, quote, selected)

    def test_live_snapshots_must_advance_and_reject_a_return_to_prior_authority(self):
        quality = joint.quote_quality(self.request, self.quote, self.rule, 1200)
        sample = {**quality, "outcome": "served", "oracle": None, "latencyMs": 15, "elapsedMs": 15}
        rule = {**self.rule, "min_oracle_matches": 0, "max_oracle_gap_atoms": None, "min_snapshot_advances": 1}
        self.assertFalse(joint.measure_case([sample, sample], rule)["passed"])
        reference = sample["snapshotRef"]
        advanced = {**sample, "snapshotRef": {**reference, "block": {
            **reference["block"], "number_or_slot": 52, "hash": "finalized-52"}}}
        measured = joint.measure_case([sample, advanced], rule)
        self.assertTrue(measured["passed"])
        preceding = measured["snapshotProgress"]["lastAccepted"]
        rollback = joint.measure_case([sample, advanced], rule, preceding)
        self.assertEqual(rollback["snapshotProgress"]["authorityRegressions"], 1)
        self.assertFalse(rollback["passed"])
        reorg = {**sample, "snapshotRef": {**reference, "canonical_epoch": 5}}
        measured = joint.measure_case([reorg], {**rule, "min_snapshot_advances": 0}, preceding)
        self.assertTrue(measured["passed"])

    def test_fault_requires_an_observed_process_identity(self):
        pids = {"owner": 42}
        with self.assertRaisesRegex(ValueError, "never observed running"):
            joint.observe_fault("owner", pids, {}, {"owner": None})
        self.assertIsNone(joint.observe_fault("owner", pids, {"owner": "original"},
                                               {"owner": {"started": "original"}}))
        observed = joint.observe_fault("owner", pids, {"owner": "original"}, {"owner": None})
        self.assertEqual(observed["pid"], 42)
        self.assertEqual(observed["originalStart"], "original")

    def test_process_cpu_time_keeps_fractional_and_multiday_values(self):
        self.assertEqual(joint.cpu_seconds("0:00.25"), 0.25)
        self.assertEqual(joint.cpu_seconds("2-03:04:05"), 183845)


if __name__ == "__main__":
    unittest.main()
