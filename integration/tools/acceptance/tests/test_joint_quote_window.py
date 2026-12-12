import pathlib
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

import joint_quote_window as joint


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

    def test_shared_budget_accumulates_across_bases_but_not_across_search_kinds(self):
        self.quote["searchPolicyLimits"] = dict(policyVersion="quote-search-policy/194",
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
                     searchPolicyLimits=dict(policyVersion="quote-search-policy/193"),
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
