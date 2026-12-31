use serde_json::{json, Value};

fn positive(value: &Value) -> bool {
    value.as_u64().is_some_and(|n| n > 0)
}

pub(super) fn attempt_timed_out(cost: &Value) -> bool {
    positive(&cost["simulationAttemptDeadlineHits"])
        || positive(&cost["sharedSimulationAttemptDeadlineHits"])
        || positive(&cost["preSignatureFeeReserves"]["attemptDeadlineHits"])
}

// Summarize only after the final plan has been selected. A counter equal to
// its cap, a non-exhaustive heuristic or a missing price alone proves no cut.
pub(super) fn publish(quality: &mut Value) {
    let search = &quality["candidateSearch"];
    let supplement = &search["supplement"];
    let probe_reason = &search["executionFeePruning"]["reason"];
    let probe_path_limit = search["executionFeePruning"]["pathLimitHit"] == true;
    let allocation = &quality["allocationSearch"];
    let cost = &quality["costRanking"];
    let reserves = &cost["preSignatureFeeReserves"];
    let verification = &quality["verifiedExecutionSearch"];
    let shared = &quality["sharedSearch"];
    let branch_limit = super::shared_candidates::FLOWS
        .iter()
        .any(|flow| shared[flow.quality_field()]["branchTruncated"] == true);
    let pricing_interrupted = positive(&cost["optimizer"]["interrupted_candidates"]);
    let busy_reason = if positive(&cost["unavailableReasons"]["SBF_SIMULATION_BUSY"]) {
        "SBF_SIMULATION_BUSY"
    } else {
        "SIMULATION_BUSY"
    };
    let allocation_deadline = allocation["refinementDeadlineHit"] == true;
    let traversal = search["traversalLimitHit"] == true
        || supplement["traversalLimitHit"] == true
        || search["traversalBudget"]["budgetExhausted"] == true
        || quality["traversalBudget"]["budgetExhausted"] == true;

    let reasons = [
        (
            "CANDIDATE_LIMIT",
            positive(&search["candidateLimitDropped"]) || positive(&search["droppedLabels"])
                || supplement["candidateLimitHit"] == true,
        ),
        ("POOL_LIMIT", search["poolLimitHit"] == true),
        (
            "SEARCH_WORK_LIMIT",
            search["searchWorkLimitHit"] == true || supplement["bfsLimitHit"] == true
                || supplement["priceLimitHit"] == true || supplement["verificationLimitHit"] == true,
        ),
        ("TRAVERSAL_LIMIT", traversal),
        (
            "CANDIDATE_DEADLINE",
            search["refinementDeadlineHit"] == true || supplement["deadlineHit"] == true,
        ),
        ("ALLOCATION_LIMIT", allocation["allocationLimitHit"] == true),
        ("ALLOCATION_DEADLINE", allocation_deadline),
        ("SHARED_BRANCH_LIMIT", branch_limit),
        ("SHARED_DAG_INTEGER_LIMIT", shared["sharedDag"]["integerTruncated"] == true),
        ("SHARED_DAG_REFINEMENT_LIMIT", shared["sharedDag"]["refinementTruncated"] == true),
        (
            "OPTIONAL_EVIDENCE_DEADLINE",
            quality["optionalEvidenceDeadlineHit"] == true,
        ),
        (
            "SHARED_REFINEMENT_DEADLINE",
            quality["sharedRefinementDeadlineHit"] == true,
        ),
        (
            "FEE_PROBE_PATH_LIMIT",
            probe_reason == "PROBE_PATH_LIMIT"
                || (probe_path_limit && probe_reason != "NO_COMPARABLE_EXECUTION_MODEL"),
        ),
        (
            "SIMULATION_LIMIT",
            probe_reason == "PROBE_PLAN_LIMIT"
                || positive(&cost["unavailableReasons"]["MAX_SIMULATION_PLANS"])
                || cost["sharedSimulationBudgetExhausted"] == true
                || reserves["planLimitHit"] == true,
        ),
        (
            "SIMULATION_DEADLINE",
            probe_reason == "PROBE_DEADLINE"
                || cost["simulationDeadlineHit"] == true || cost["sharedSimulationDeadlineHit"] == true,
        ),
        ("SIMULATION_ATTEMPT_DEADLINE", attempt_timed_out(cost)),
        (busy_reason, cost["simulationBusyCutoff"] == true),
        ("PRICING_INTERRUPTED", pricing_interrupted),
        (
            "VERIFICATION_LIMIT",
            verification["candidateLimitHit"] == true,
        ),
        ("VERIFICATION_DEADLINE", verification["deadlineHit"] == true),
    ]
    .into_iter()
    .filter_map(|(reason, hit)| hit.then_some(reason))
    .collect::<Vec<_>>();
    quality["budgetExhausted"] = (!reasons.is_empty()).into();
    quality["budgetReasons"] = json!(reasons);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_and_plan_limits_are_both_published_without_masking_deadline() {
        let mut quality = json!({
            "candidateSearch": {
                "executionFeePruning": {
                    "reason": "PROBE_PLAN_LIMIT", "pathLimitHit": true
                }
            },
            "costRanking": {}, "allocationSearch": {}, "verifiedExecutionSearch": {},
            "sharedSearch": {"sharedDag": {}}
        });
        publish(&mut quality);
        assert_eq!(
            quality["budgetReasons"],
            json!(["FEE_PROBE_PATH_LIMIT", "SIMULATION_LIMIT"])
        );
        quality["candidateSearch"]["executionFeePruning"]["reason"] = "PROBE_DEADLINE".into();
        publish(&mut quality);
        assert_eq!(
            quality["budgetReasons"],
            json!(["FEE_PROBE_PATH_LIMIT", "SIMULATION_DEADLINE"])
        );
    }

    #[test]
    fn completed_at_cap_and_unpriced_are_not_interruptions() {
        let mut quality = json!({
            "candidateSearch": {"maxCandidates":1, "retainedPaths":1},
            "allocationSearch": {"evaluations":7, "maxEvaluations":7, "exhaustiveWithinGrid":false},
            "sharedSearch":{"sharedDag":{"integerReplays":64,"refinementReplays":32,
                "branchEvaluations":256,"integerTruncated":false,"refinementTruncated":false,
                "branchTruncated":false}},
            "costRanking": {"simulationAttempts":2, "maxSimulationPlans":2, "simulationRetryable":true,
                "optimizer":{"interrupted_candidates":0}, "costAdjustmentApplied":false},
            "traversalBudget":{"consumedSteps":4, "maxTouchedTicks":4, "budgetExhausted":false}
        });
        publish(&mut quality);
        assert_eq!(quality["budgetExhausted"], false);
        assert_eq!(quality["budgetReasons"], json!([]));
    }

    #[test]
    fn publish_exposes_split_capacity_limits_in_the_response_quality() {
        let mut response = json!({
            "kind": "EXACT_IN",
            "routes": [],
            "quality": {
                "candidateSearch": {
                    "searchWorkLimitHit": true,
                    "executionFeePruning": {}
                },
                "allocationSearch": {"allocationLimitHit": true},
                "costRanking": {},
                "verifiedExecutionSearch": {},
                "sharedSearch": {"sharedDag": {}}
            }
        });
        publish(&mut response["quality"]);
        assert_eq!(response["quality"]["budgetExhausted"], true);
        assert_eq!(
            response["quality"]["budgetReasons"],
            json!(["SEARCH_WORK_LIMIT", "ALLOCATION_LIMIT"])
        );
    }

    #[test]
    fn busy_only_marks_a_cut_when_it_stopped_cost_ranking() {
        let mut quality = json!({
            "costRanking": {"unavailableReasons":{"SIMULATION_BUSY":1},"simulationRetryable":true}
        });
        publish(&mut quality);
        assert_eq!(quality["budgetExhausted"], false);
        assert_eq!(quality["budgetReasons"], json!([]));

        quality["costRanking"]["simulationBusyCutoff"] = true.into();
        quality["costRanking"]["optimizer"] = json!({"interrupted_candidates":1});
        publish(&mut quality);
        assert_eq!(quality["budgetExhausted"], true);
        assert_eq!(quality["budgetReasons"], json!(["SIMULATION_BUSY","PRICING_INTERRUPTED"]));
    }

    #[test]
    fn independent_limits_and_deadlines_have_stable_distinct_reasons() {
        let mut quality = json!({
            "candidateSearch": {"candidateLimitDropped":2, "droppedLabels":1, "poolLimitHit":true,
                "searchWorkLimitHit":true, "traversalLimitHit":true, "refinementDeadlineHit":true},
            "traversalBudget":{"budgetExhausted":true},
            "allocationSearch": {"budgetExhausted":true, "refinementDeadlineHit":true},
            "optionalEvidenceDeadlineHit":true, "sharedRefinementDeadlineHit":true,
            "costRanking": {"sharedSimulationBudgetExhausted":true,
                "simulationDeadlineHit":true, "sharedSimulationDeadlineHit":true,
                "simulationAttemptDeadlineHits":1, "sharedSimulationAttemptDeadlineHits":2,
                "preSignatureFeeReserves":{"attemptDeadlineHits":1, "planLimitHit":true},
                "optimizer":{"interrupted_candidates":2}},
            "verifiedExecutionSearch":{"candidateLimitHit":true, "deadlineHit":true}
        });
        publish(&mut quality);
        assert_eq!(quality["budgetExhausted"], true);
        assert_eq!(
            quality["budgetReasons"],
            json!([
                "CANDIDATE_LIMIT",
                "POOL_LIMIT",
                "SEARCH_WORK_LIMIT",
                "TRAVERSAL_LIMIT",
                "CANDIDATE_DEADLINE",
                "ALLOCATION_DEADLINE",
                "OPTIONAL_EVIDENCE_DEADLINE",
                "SHARED_REFINEMENT_DEADLINE",
                "SIMULATION_LIMIT",
                "SIMULATION_DEADLINE",
                "SIMULATION_ATTEMPT_DEADLINE",
                "PRICING_INTERRUPTED",
                "VERIFICATION_LIMIT",
                "VERIFICATION_DEADLINE"
            ])
        );
    }

    #[test]
    fn allocation_limit_can_coexist_with_other_interruptions() {
        let mut quality = json!({
            "allocationSearch": {"budgetExhausted":true, "allocationLimitHit":false,
                "evaluations":2, "maxEvaluations":2},
            "costRanking":{"optimizer":{"interrupted_candidates":1}}
        });
        publish(&mut quality);
        assert_eq!(quality["budgetReasons"], json!(["PRICING_INTERRUPTED"]));
        quality["allocationSearch"]["allocationLimitHit"] = true.into();
        publish(&mut quality);
        assert_eq!(quality["budgetReasons"], json!(["ALLOCATION_LIMIT", "PRICING_INTERRUPTED"]));
        quality["traversalBudget"] = json!({"budgetExhausted":true});
        quality["allocationSearch"]["refinementDeadlineHit"] = true.into();
        publish(&mut quality);
        assert_eq!(quality["budgetReasons"], json!([
            "TRAVERSAL_LIMIT", "ALLOCATION_LIMIT", "ALLOCATION_DEADLINE", "PRICING_INTERRUPTED"
        ]));
    }

    #[test]
    fn late_or_optional_interruptions_alone_are_visible() {
        for (mut quality, reason) in [
            (
                json!({"optionalEvidenceDeadlineHit":true}),
                "OPTIONAL_EVIDENCE_DEADLINE",
            ),
            (
                json!({"verifiedExecutionSearch":{"candidateLimitHit":true}}),
                "VERIFICATION_LIMIT",
            ),
            (
                json!({"costRanking":{"preSignatureFeeReserves":{"attemptDeadlineHits":1}}}),
                "SIMULATION_ATTEMPT_DEADLINE",
            ),
            (
                json!({"costRanking":{"optimizer":{"interrupted_candidates":1}}}),
                "PRICING_INTERRUPTED",
            ),
            (
                json!({"allocationSearch":{"budgetExhausted":true, "refinementDeadlineHit":true,
                    "offGridPending":3, "evaluations":7, "maxEvaluations":100}}),
                "ALLOCATION_DEADLINE",
            ),
            (
                json!({"allocationSearch":{"budgetExhausted":true, "allocationLimitHit":true}}),
                "ALLOCATION_LIMIT",
            ),
        ] {
            publish(&mut quality);
            assert_eq!(quality["budgetExhausted"], true);
            assert_eq!(quality["budgetReasons"], json!([reason]));
        }
    }
}
