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
