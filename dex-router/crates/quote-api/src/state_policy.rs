use super::*;
use super::quote_capacity::{QueueOutcome, Reservation, Scope};
use xone_domain::{BlockRef, SnapshotRef};
use xone_protocol_math::work_budget::{with_traversal_budget, with_traversal_deadline, TraversalUsage};

#[derive(Default)]
struct QuoteProgress {
    traversal: Arc<AtomicU64>,
    fees: Arc<candidate_costs::FeeAttempts>,
    minimum_height: AtomicU64,
    // A hint to wait for one exact publication. Never an observation
    // for the old quote or a substitute for reading HEAD on the retry.
    owner_child: std::sync::OnceLock<OwnerObservation>,
    published: AtomicBool,
    capacity: Mutex<AttemptCapacity>,
}

#[derive(Default)]
enum AttemptCapacity {
    #[default]
    Idle,
    Reserved(Reservation),
    Blocked(Scope),
}

impl QuoteProgress {
    fn replace_capacity(&self, next: AttemptCapacity) -> AttemptCapacity {
        let mut current = self.capacity.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *current, next)
    }
}

tokio::task_local! {
    static QUOTE_PROGRESS: Arc<QuoteProgress>;
}

pub(super) fn mark_capacity_blocked(scope: Scope) -> bool {
    QUOTE_PROGRESS.try_with(|p| p.replace_capacity(AttemptCapacity::Blocked(scope))).is_ok()
}

pub(super) fn take_reserved_capacity() -> Option<Reservation> {
    match QUOTE_PROGRESS.try_with(|p| p.replace_capacity(AttemptCapacity::Idle)) {
        Ok(AttemptCapacity::Reserved(reserved)) => Some(reserved),
        _ => None,
    }
}

pub(super) fn quote_traversal_counter() -> Option<Arc<AtomicU64>> {
    QUOTE_PROGRESS.try_with(|p| p.traversal.clone()).ok()
}

pub(super) fn quote_fee_attempts() -> Option<Arc<candidate_costs::FeeAttempts>> {
    QUOTE_PROGRESS.try_with(|p| p.fees.clone()).ok()
}

pub(super) fn mark_plan_published() {
    QUOTE_PROGRESS.with(|p| p.published.store(true, Ordering::Relaxed));
}

pub(super) fn calculate_quote_traversal<T>(
    limit: Option<u64>,
    consumed: Option<&AtomicU64>,
    deadline: Instant,
    calculate: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<TraversalUsage>)> {
    let calculate = || with_traversal_deadline(deadline, calculate);
    let Some(limit) = limit else {
        return calculate().map(|value| (value, None));
    };
    let previous = consumed.map_or(0, |counter| counter.load(Ordering::Relaxed));
    let (result, mut usage) = with_traversal_budget(limit.saturating_sub(previous), calculate)?;
    if let Some(counter) = consumed {
        counter.fetch_add(usage.consumed, Ordering::Relaxed);
    }
    usage.limit = limit;
    usage.consumed += previous;
    result.map(|value| (value, Some(usage)))
}

pub(super) struct SearchPolicy {
    config: Arc<ConfigSnapshot>,
    digest: Result<String>,
}

impl Api {
    pub(super) fn search_policy_hash(&self) -> Result<String> {
        let memo = self.search_policy.get_or_init(|| SearchPolicy {
            config: self.config.clone(),
            digest: search_policy_hash(&self.config),
        });
        let digest = if Arc::ptr_eq(&memo.config, &self.config) {
            memo.digest.clone()?
        } else {
            search_policy_hash(&self.config)?
        };
        if digest != self.quote_policy.search_policy_hash {
            return Err(err("QUOTE_VIEW_POLICY_MISMATCH"));
        }
        Ok(digest)
    }

    pub(super) fn search_policy_limits(&self) -> Value {
        search_policy_limits(&self.config)
    }

    pub(super) fn replay_for_build<T>(
        &self,
        deadline: Instant,
        replay: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let replay = || with_traversal_deadline(deadline, replay);
        let result = if let Some(limit) = self.config.config.routing.max_touched_ticks {
            let (result, _) = with_traversal_budget(limit, replay)?;
            result?
        } else {
            replay()?
        };
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        Ok(result)
    }
}

const SEARCH_POLICY_VERSION: &str = "quote-search-policy/223";
const CANDIDATE_RESERVE_DIVISOR: u32 = 2;
const ALLOCATION_RESERVE_DIVISOR: u32 = 4;
const EVIDENCE_RESERVE_DIVISOR: u32 = 2;

pub(super) fn search_policy_limits(config: &xone_config::ConfigSnapshot) -> Value {
    let config = &config.config;
    let mut limits = json!({
        "maxHops": config.routing.max_hops,
        "maxSplits": config.routing.max_splits,
        "maxCandidates": config.routing.max_candidates,
        "maxExpansions": config.routing.max_expansions,
        "maxPoolsPerHop": config.routing.max_pools_per_hop,
        "maxAllocationEvaluations": config.routing.allocation_evaluation_limit(),
        "maxTouchedTicks": config.routing.max_touched_ticks,
        "traversalCounting": xone_protocol_math::work_budget::COUNTING_RULE,
        "candidateTraversalPolicy": xone_routing::CANDIDATE_TRAVERSAL_POLICY,
        "planAdmissionPolicy": "VALIDATE_COMPLETE_EXECUTION_PLAN_BEFORE_RANKING",
        "maxSingletonCapacityProbes": xone_routing::MAX_CAPACITY_REFINEMENT_PROBES,
        "independentGridTraversalPolicy": xone_optimizer::GRID_TRAVERSAL_POLICY,
        "independentGridAdmissionEvaluationDivisor": xone_optimizer::GRID_ADMISSION_EVALUATION_DIVISOR,
        "exactInIndependentGridPrefixesPerCell": xone_optimizer::EXACT_IN_GRID_PREFIXES_PER_CELL,
        "exactOutIndependentGridPrefixesPerCell": xone_optimizer::exact_out::EXACT_OUT_GRID_PREFIXES_PER_CELL,
        "maxRouteReplacementsPerRefinementStep": xone_optimizer::MAX_LOCAL_SPLIT_ROUTE_REPLACEMENTS,
        "maxSharedRouteOrderSwapsPerRefinementStep": xone_optimizer::MAX_LOCAL_SPLIT_ORDER_SWAPS,
        "maxLocalSplitMergesPerRefinementStep": xone_optimizer::MAX_LOCAL_SPLIT_MERGES,
        "maxLocalSplitExpansionsPerRefinementStep": xone_optimizer::MAX_LOCAL_SPLIT_EXPANSIONS,
        "maxSplitRefinementStarts": xone_optimizer::MAX_SPLIT_REFINEMENT_STARTS,
        "earlySplitRefinementEvaluationDivisor": xone_optimizer::EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR,
        "earlySplitRefinementTraversalPolicy": xone_optimizer::EARLY_SPLIT_REFINEMENT_TRAVERSAL_POLICY,
        "splitRefinementStartPolicy": xone_optimizer::SPLIT_REFINEMENT_START_POLICY,
        "splitEvaluationPolicy": xone_optimizer::SPLIT_EVALUATION_POLICY,
        "orderedSplitSeedTraversalPolicy": xone_optimizer::SPLIT_SEED_TRAVERSAL_POLICY,
        "singleRouteCostSeedPolicy": "AT_MOST_HALF_ORDINARY_EXECUTION_ATTEMPTS_WHEN_SPLITS_ELIGIBLE_ROUNDED_UP",
        "maxAdditionalSharedV2Bases": xone_optimizer::MAX_SPLIT_REFINEMENT_STARTS,
        "sharedFeePlanReserveDivisor": candidate_costs::SHARED_FEE_RESERVE_DIVISOR,
        "sharedFeePlanReserveRounding": "CEILING",
        "maxReservedSharedFeePlans": xone_optimizer::MAX_SPLIT_REFINEMENT_STARTS,
        "minOrdinaryPlansWhenReservingSharedFees": candidate_costs::MIN_ORDINARY_FEE_PLANS,
        "maxVerifiedOrderedFallbacks": candidate_costs::MAX_VERIFIED_ORDERED_FALLBACKS,
        "maxVerifiedQuoteExecutions": super::quote_verification::MAX_VERIFIED_SHARED_EXECUTIONS
            + candidate_costs::MAX_VERIFIED_ORDERED_FALLBACKS + 1,
        "verifiedExecutionTimePolicy": "REMAINING_TIME_DIVIDED_AMONG_UNTRIED_PLANS",
        "maxSharedCurveRepricings": xone_routing::exact_out::MAX_SHARED_CURVE_REPRICINGS,
        "splitParts": config.routing.split_parts,
        "quoteTimeoutMs": config.api.quote_timeout_ms,
        "evmCandidateCostMaxPlans": config.simulation.candidate_cost_max_plans,
        "solanaCandidateCostMaxPlans": config.simulation.solana_candidate_cost_max_plans,
        "evmCandidateCostAttemptTimeoutMs": candidate_costs::fee_attempt_timeout_ms(&config.simulation, false),
        "solanaCandidateCostAttemptTimeoutMs": candidate_costs::fee_attempt_timeout_ms(&config.simulation, true),
    });
    limits["policyVersion"] = SEARCH_POLICY_VERSION.into();
    limits["supplement"] = json!({
        "maxLabelsPerTokenPerHop": xone_routing::MAX_SUPPLEMENT_LABELS,
        "maxBfsEdges": xone_routing::MAX_SUPPLEMENT_BFS_EDGES,
        "maxPrices": xone_routing::MAX_SUPPLEMENT_PRICES,
        "maxVerifications": xone_routing::MAX_SUPPLEMENT_VERIFICATIONS,
        "maxAddedCandidates": xone_routing::MAX_SUPPLEMENT_CANDIDATES,
        "remainingTimeDivisor": xone_routing::SUPPLEMENT_TIME_DIVISOR,
        "requestRemainingTimeDivisor": xone_routing::SUPPLEMENT_REQUEST_TIME_DIVISOR,
    });
    limits["multiAssetPoolSlotPolicy"] = "ONE_SLOT_PER_PHYSICAL_POOL_PER_PREFIX".into();
    limits["candidateSimulationBudgetScope"] =
        "REQUEST_ACROSS_REFRESH_ORDINARY_AND_SHARED_OP_TEMPLATES_SEPARATE".into();
    limits["maxFeeProbePaths"] = xone_routing::MAX_FEE_PROBE_PATHS.into();
    limits["feeProbePlanDivisor"] = candidate_costs::FEE_PROBE_PLAN_DIVISOR.into();
    limits["feeProbeTimeDivisor"] = candidate_costs::FEE_PROBE_TIME_DIVISOR.into();
    limits["feeProbeSelectionPolicy"] =
        "GROSS_ORDERED_PREFIX_WITH_EDGE_TIE_BREAK_AND_GROSS_FALLBACK".into();
    limits["v3ActiveSharedSplit"] = json!({
        "scope": "SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3",
        "policy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND",
        "maxPairs": xone_optimizer::MAX_SHARED_CURVE_PAIRS,
        "maxProposalsPerPair": xone_optimizer::MAX_V3_ACTIVE_SHARED_PROPOSALS,
    });
    limits["v3ActiveRouteSplit"] = json!({
        "scope": "INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR",
        "policy": "ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND",
        "maxRoutes": xone_optimizer::MAX_CURVES,
        "maxProposalsPerSubset": xone_optimizer::MAX_V3_ACTIVE_ROUTE_PROPOSALS,
    });
    limits["baseMixedV3Split"] = json!({
        "scope": "BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR",
        "policy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY",
        "maxLegs": xone_optimizer::MAX_CURVES,
        "maxPairs": xone_optimizer::MAX_CURVES,
        "maxBoundariesPerPair": xone_optimizer::MAX_V3_ROUNDING_BOUNDARIES,
        "maxProposalsPerPair": xone_optimizer::MAX_BASE_MIXED_V3_PROPOSALS,
    });
    limits["v3FeeRounding"] = json!({
        "scope": "INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR",
        "policy": "ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY",
        "centerPolicy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND",
        "maxActiveCentersPerPair": 1,
        "maxBoundariesPerPair": xone_optimizer::MAX_V3_ROUNDING_BOUNDARIES,
        "maxProposalsPerPair": xone_optimizer::MAX_V3_ROUNDING_PROPOSALS,
    });
    limits["singleRouteCostSeedOrder"] = candidate_costs::Pruning::single_route_order(
        config.simulation.candidate_cost_max_plans,
        config.routing.max_splits,
    ).into();
    limits["minIntermediateDegree"] = xone_routing::MIN_INTERMEDIATE_DEGREE.into();
    limits["finalCandidateRetentionPolicy"] =
        "FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_CONNECTED_AND_SHARED_V2".into();
    let price = config.simulation.solana_compute_unit_price_micro_lamports;
    if price > 0 {
        limits["solanaComputeUnitPriceMicroLamports"] = price.to_string().into();
    }
    // Each stage reserves a fraction of the time left when that stage starts.
    limits["remainingTimeReserveDivisors"] = json!({
        "candidateRefinement": CANDIDATE_RESERVE_DIVISOR,
        "allocationRefinement": ALLOCATION_RESERVE_DIVISOR,
        "optionalEvidence": EVIDENCE_RESERVE_DIVISOR,
    });
    limits["sharedPairOrderPolicy"] = "REVERSE_SAME_ATOMIC_AMOUNTS_DURING_TRUNCATED_REFINEMENT".into();
    limits["maxSharedTwoPathRefinementAtoms"] = xone_optimizer::MAX_SHARED_PAIR_ATOMS.into();
    limits["maxSharedIntegerPlans"] = xone_optimizer::MAX_SHARED_INTEGER_PLANS.into();
    limits["sharedIntegerRefinementPolicy"] =
        "AFTER_COMPLETE_GRID_WITHIN_REMAINING_EVALUATION_AND_TIME_BUDGET".into();
    limits["exactInSharedTripleRefinement"] = json!({
        "scope": "THREE_SPLIT_ELIGIBLE_PATHS_WITH_SHARED_STATE_ABOVE_INTEGER_PLAN_LIMIT",
        "policy": "NEAR_THIRDS_AND_TWO_QUARTERS_PLUS_ONE_ALL_ORDERS_AFTER_COMPLETE_GRID",
        "maxOrderAtoms": xone_optimizer::MAX_SHARED_PAIR_ATOMS,
        "maxIntegerPlans": xone_optimizer::MAX_SHARED_INTEGER_PLANS,
        "maxProposals": xone_optimizer::MAX_SHARED_TRIPLE_PROPOSALS,
    });
    limits["sharedTripleNeighborhood"] = json!({
        "policy": "NEAREST_THIRD_FIRST_TWO_ALL_ORDERS_AFTER_COMPLETE_GRID",
        "maxOrderAtoms": xone_optimizer::MAX_SHARED_PAIR_ATOMS,
        "maxIntegerPlans": xone_optimizer::MAX_SHARED_INTEGER_PLANS,
        "radiusAtoms": xone_optimizer::SHARED_TRIPLE_RADIUS,
        "maxProposals": xone_optimizer::MAX_SHARED_TRIPLE_NEIGHBORS,
        "exactIn": true,
        "exactOut": true,
    });
    limits["sharedTripleReserveSeeds"] = json!({
        "policy": "UNISWAP_V2_COMPLETE_AGGREGATE_PRIOR_FLOW_BEST_PER_ORDER",
        "maxOrderAtoms": xone_optimizer::MAX_SHARED_PAIR_ATOMS,
        "maxHops": xone_optimizer::MAX_SHARED_V2_TRIPLE_HOPS,
        "maxEstimates": xone_optimizer::MAX_SHARED_V2_TRIPLE_ESTIMATES,
        "maxProposals": xone_optimizer::MAX_SHARED_V2_TRIPLE_PROPOSALS,
        "minRemainingEvaluations": xone_optimizer::MAX_SHARED_V2_TRIPLE_PROPOSALS,
        "exactIn": true,
        "exactOut": true,
    });
    limits["sharedPairReserveSeeds"] = json!({
        "policy": "UNISWAP_V2_COMPLETE_ORDERED_PAIR_BEST_PER_ORDER",
        "maxOrderAtoms": xone_optimizer::MAX_SHARED_PAIR_ATOMS,
        "maxHops": xone_optimizer::MAX_SHARED_V2_TRIPLE_HOPS,
        "maxEstimates": xone_optimizer::MAX_SHARED_V2_PAIR_ESTIMATES,
        "maxProposals": xone_optimizer::MAX_SHARED_V2_PAIR_PROPOSALS,
        "minRemainingEvaluations": xone_optimizer::MAX_SHARED_V2_TRIPLE_PROPOSALS
            + xone_optimizer::MAX_SHARED_V2_PAIR_PROPOSALS,
        "exactIn": true,
        "exactOut": true,
    });
    limits["sharedCurveSeeds"] = json!({
        "policy": "EQUAL_MARGINAL_BRANCHES_BOTH_ORDERS_WITH_ORDERED_REPLAY",
        "exactIn": "SHARED_SUFFIX",
        "exactOut": "SHARED_PREFIX",
        "mapped": {
            "exactIn": "SHARED_PREFIX",
            "exactOut": "SHARED_SUFFIX",
            "pairBudget": "REMAINING_AFTER_DIRECT_BRANCH_SPLITS",
            "allocation": "MAP_TOTAL_TO_BRANCHES_THEN_INVERT_FIRST_FILL_PER_ORDER",
        },
        "minAmountExclusive": xone_optimizer::MAX_SHARED_PAIR_ATOMS.max(config.routing.split_parts),
        "maxPairs": xone_optimizer::MAX_SHARED_CURVE_PAIRS,
        "maxProposalsPerPair": 4 + xone_optimizer::MAX_V3_ACTIVE_SHARED_PROPOSALS,
    });
    limits["offGridPendingScope"] = "QUEUED_UNEVALUATED_PLANS_ONLY".into();
    limits["capacityOrderPolicy"] = "ONE_REJECTED_EQUAL_PAIR_RETRY_PRESERVING_GRID_BUDGET".into();
    limits["maxIndependentGridParts"] = xone_optimizer::MAX_INDEPENDENT_GRID_PARTS.into();
    limits["minIndependentGridEvaluations"] = xone_optimizer::MIN_INDEPENDENT_GRID_EVALUATIONS.into();
    limits["maxIndependentGridReplays"] = xone_optimizer::MAX_INDEPENDENT_GRID_REPLAYS.into();
    limits["independentGridReplayPolicy"] = xone_optimizer::INDEPENDENT_GRID_REPLAY_POLICY.into();
    limits["solanaAtomicPacketAdmission"] =
        "SWAP_AND_REQUIRED_COMPUTE_INSTRUCTIONS_WITH_EXISTING_ACCOUNTS".into();
    limits["maxSolanaPacketBytes"] = xone_execution_plan::solana_unsigned::MAX_PACKET_BYTES.into();
    limits["maxSolanaPacketInstructions"] =
        xone_execution_plan::solana_unsigned::MAX_INSTRUCTIONS.into();
    limits["maxSplitCapacityRoutes"] = xone_routing::MAX_SPLIT_CAPACITY_ROUTES.into();
    limits["maxSplitCapacityChecks"] = xone_routing::MAX_SPLIT_CAPACITY_CHECKS.into();
    limits["maxCapacityRefinementProbes"] = xone_routing::MAX_CAPACITY_REFINEMENT_PROBES.into();
    limits["candidatePairProbePolicy"] = xone_routing::CANDIDATE_PAIR_PROBE_POLICY.into();
    limits["maxOffGridConflictRetries"] = xone_optimizer::MAX_OFF_GRID_CONFLICT_RETRIES.into();
    limits["maxSharedCapacityOrders"] = xone_optimizer::MAX_SHARED_CAPACITY_ORDERS.into();
    limits["ordinaryFeeDominancePolicy"] =
        "FAST_STRICT_ZERO_FEE_BOUND_PRESERVES_GROSS_FALLBACK_AND_SINGLE_ROUTE_BASELINE".into();
    limits["verifiedGrossFallbackPolicy"] =
        "RESERVE_ONE_SLOT_FOR_AN_AVAILABLE_GROSS_FALLBACK_PER_CANDIDATE_GROUP".into();
    limits["verifiedSharedBindingDeadlinePolicy"] =
        "KEEP_COMPLETED_BINDINGS_AND_RESERVE_TIME_FOR_INDEPENDENT_VERIFICATION".into();
    limits["verifiedAttemptTimePolicy"] =
        "EQUAL_REMAINING_RANKED_SHARES_WITH_ONE_SHARE_FOR_GROSS_FALLBACKS".into();
    limits["sharedCandidateTimePolicy"] =
        "EQUAL_REMAINING_TEMPLATE_SHARES_WITH_ONE_SHARE_FOR_ALTERNATE_BASES".into();
    limits["feeTopologySeed"] = json!({
        "policy": "BALANCED_PROBES_THEN_GROSS_AND_UNTRIED_ROUTES",
        "maxProbes": xone_optimizer::cost_scoring::MAX_FEE_TOPOLOGY_PROBES,
        "probeTimeDivisor": xone_optimizer::cost_scoring::FEE_TOPOLOGY_PROBE_TIME_DIVISOR,
        "attemptPolicy": "AT_MOST_HALF_REMAINING_ORDINARY_ATTEMPTS_ROUNDED_UP",
        "attemptExclusions": ["SHARED_BASIS_ONLY", "ZERO_FEE_BOUND_DOMINATED"],
    });
    limits["sharedV2BranchSearch"] = json!({
        "maxEvaluations": xone_optimizer::shared_v2::BRANCH_EVALUATIONS,
        "largeBranchParts": xone_optimizer::shared_v2::LARGE_BRANCH_PARTS,
    });
    limits["sharedV2BranchTripleSeed"] = json!({
        "maxAtoms": xone_optimizer::shared_v2::MAX_BRANCH_TRIPLE_ATOMS,
        "maxBranchHops": xone_optimizer::shared_v2::MAX_BRANCH_TRIPLE_HOPS,
        "maxEstimates": xone_optimizer::shared_v2::MAX_BRANCH_TRIPLE_ESTIMATES,
        "maxProposals": xone_optimizer::shared_v2::MAX_BRANCH_TRIPLE_PROPOSALS,
        "maxExactOutAtoms": xone_optimizer::shared_v2::MAX_BRANCH_TRIPLE_OUTPUT_ATOMS,
        "maxExactOutEstimates": xone_optimizer::shared_v2::MAX_BRANCH_TRIPLE_OUTPUT_ESTIMATES,
    });
    limits["sharedV2DagIntegerSearch"] = json!({
        "maxOrderAtoms": xone_optimizer::shared_v2::dag::MAX_INTEGER_FLOW_ATOMS,
        "maxReplays": xone_optimizer::shared_v2::dag::MAX_INTEGER_FLOW_REPLAYS,
    });
    limits["sharedV2DagRefinement"] = json!({
        "maxReplays": xone_optimizer::shared_v2::dag::MAX_REFINEMENT_REPLAYS,
        "policy": xone_optimizer::shared_v2::dag::REFINEMENT_POLICY,
    });
    limits
}

pub(super) fn search_policy_hash(config: &xone_config::ConfigSnapshot) -> Result<String> {
    hash(&json!({
        "version": SEARCH_POLICY_VERSION,
        "economicPolicyHash": config.economic_hash,
        "limits": search_policy_limits(config),
        "exactInStrategy": xone_routing::EXACT_IN_SEARCH_STRATEGY,
        "exactOutStrategy": xone_routing::exact_out::SEARCH_STRATEGY,
    }))
}

pub(super) fn candidate_refinement_cutoff(request_deadline: Instant) -> Instant {
    let remaining = request_deadline.saturating_duration_since(Instant::now());
    request_deadline - remaining / CANDIDATE_RESERVE_DIVISOR
}

pub(super) fn allocation_refinement_cutoff(request_deadline: Instant) -> Instant {
    let remaining = request_deadline.saturating_duration_since(Instant::now());
    // Leave a share for sealing the plan, checking the source and responding.
    request_deadline - remaining / ALLOCATION_RESERVE_DIVISOR
}

pub(super) fn optional_evidence_cutoff(request_deadline: Instant) -> Instant {
    let remaining = request_deadline.saturating_duration_since(Instant::now());
    request_deadline - remaining / EVIDENCE_RESERVE_DIVISOR
}

pub(super) fn optional_evidence_budget_available(cancelled: &AtomicBool, cutoff: Instant) -> bool {
    !cancelled.load(Ordering::Relaxed)
        && Instant::now() < cutoff
        && xone_protocol_math::work_budget::check_traversal_budget().is_ok()
}

pub(super) fn can_reuse_quote(response: &Value) -> bool {
    let quality = &response["quality"];
    let Some(reasons) = quality["budgetReasons"].as_array() else {
        return false;
    };
    quality["budgetExhausted"] == !reasons.is_empty()
        && quality["candidateSearch"]["executionFeePruning"]["retryable"] != true
        && quality["candidateSearch"]["refinementDeadlineHit"] != true
        && quality["allocationSearch"]["refinementDeadlineHit"] != true
        && quality["optionalEvidenceDeadlineHit"] != true
        && quality["sharedRefinementDeadlineHit"] != true
        && quality["objectiveBoundUnavailable"] != "AMOUNT_MISMATCH"
        && quality["graphObjectiveBoundUnavailable"] != "AMOUNT_MISMATCH"
        && quality["costRanking"]["simulationDeadlineHit"] != true
        && !super::quote_budget::attempt_timed_out(&quality["costRanking"])
        && quality["costRanking"]["quoteCachePolicy"] != "RESIMULATE_MESSAGE_AT_CURRENT_BANK"
        && quality["costRanking"]["simulationRetryable"] != true
        && quality["costRanking"]["optimizer"]["interrupted_candidates"]
            .as_u64()
            .unwrap_or_default()
            == 0
        && quality["costRanking"]["sharedSimulationDeadlineHit"] != true
        && quality["costRanking"]["sharedSimulationRetryable"] != true
        && quality["verifiedExecutionSearch"]["deadlineHit"] != true
}

#[test]
fn search_policy_memo_is_bound_to_the_config_arc() {
    let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    let api = Api::new(config).unwrap();
    let digest = api.search_policy_hash().unwrap();
    let mut changed = api.clone();
    assert_eq!(changed.search_policy_hash().unwrap(), digest);
    assert!(Arc::ptr_eq(&changed.search_policy.get().unwrap().config, &api.config));
    Arc::make_mut(&mut changed.config).config.api.quote_timeout_ms += 1;
    assert_eq!(changed.search_policy_hash().unwrap_err().0, "QUOTE_VIEW_POLICY_MISMATCH");
    assert_eq!(api.search_policy_hash().unwrap(), digest);
}

#[test]
fn cost_seed_policy_tracks_prepricing_capacity() {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    for splits in [1, 2, 3] {
        config.config.routing.max_splits = splits;
        for plans in 0..=16 {
            config.config.simulation.candidate_cost_max_plans = plans;
            let expected = if plans >= (if splits == 1 { 4 } else { 5 }) {
                "ALL_FULL_PATHS_PRICED_NET_LEADER_FIRST_ELSE_GROSS_THEN_FUNDABLE_DIRECT"
            } else {
                "BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER"
            };
            assert_eq!(search_policy_limits(&config)["singleRouteCostSeedOrder"], expected);
        }
    }
}

#[test]
fn quote_cache_requires_consistent_budget_disclosure() {
    assert!(!can_reuse_quote(&json!({"quality": {"budgetExhausted":false}})));
    assert!(!can_reuse_quote(&json!({"quality": {"budgetExhausted":true, "budgetReasons":[]}})));
    assert!(can_reuse_quote(&json!({
        "quality": {"budgetExhausted":true, "budgetReasons":["CANDIDATE_LIMIT"]}
    })));
}

#[test]
fn quote_cache_treats_split_capacity_limits_like_other_search_limits() {
    for reason in ["SEARCH_WORK_LIMIT", "ALLOCATION_LIMIT"] {
        let quote = json!({
            "quality": {"budgetExhausted": true, "budgetReasons": [reason]}
        });
        assert!(can_reuse_quote(&quote), "{reason}");
    }
}

#[test]
fn quote_cache_skips_results_with_timed_out_optional_evidence() {
    for field in ["optionalEvidenceDeadlineHit", "sharedRefinementDeadlineHit"] {
        let mut response = json!({"quality": {"budgetExhausted":false, "budgetReasons":[]}});
        response["quality"][field] = false.into();
        assert!(can_reuse_quote(&response));
        response["quality"][field] = true.into();
        super::quote_budget::publish(&mut response["quality"]);
        assert!(!can_reuse_quote(&response));
    }
    for field in ["simulationAttemptDeadlineHits", "sharedSimulationAttemptDeadlineHits"] {
        let mut response = json!({"quality": {"costRanking": {}}});
        response["quality"]["costRanking"][field] = 1.into();
        super::quote_budget::publish(&mut response["quality"]);
        assert!(!can_reuse_quote(&response));
    }
}

#[test]
fn quote_cache_rechecks_amount_bound_mismatches() {
    for field in ["objectiveBoundUnavailable", "graphObjectiveBoundUnavailable"] {
        let mut response = json!({"quality": {"budgetExhausted":false, "budgetReasons":[]}});
        response["quality"][field] = json!("AMOUNT_MISMATCH");
        assert!(!can_reuse_quote(&response));
        response["quality"][field] = json!("MODEL_UNAVAILABLE");
        assert!(can_reuse_quote(&response));
    }
}

#[test]
fn quote_cache_rechecks_interrupted_candidate_pricing() {
    let mut quote = json!({"quality": {"costRanking": {"optimizer": {
        "interrupted_candidates": 0
    }}}});
    super::quote_budget::publish(&mut quote["quality"]);
    assert!(can_reuse_quote(&quote));
    quote["quality"]["costRanking"]["optimizer"]["interrupted_candidates"] = 1.into();
    super::quote_budget::publish(&mut quote["quality"]);
    assert!(!can_reuse_quote(&quote));
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatePolicy {
    pub consistency: Consistency,
    pub max_age_blocks: u64,
}

impl StatePolicy {
    fn max_block(&self, view: &QuoteView) -> u64 {
        // The largest possible observed block (or slot) is u64::MAX.
        view.reference
            .block
            .number_or_slot
            .saturating_add(self.max_age_blocks)
    }

    // A lagging owner cannot extend the quote past a locally committed head.
    fn check_heads(&self, view: &QuoteView, observed: &BlockRef, local: &BlockRef) -> Result<()> {
        let (low, high) = if local.number_or_slot > observed.number_or_slot {
            (observed, local)
        } else {
            (local, observed)
        };
        let distance = high.number_or_slot - low.number_or_slot;
        if (distance == 0 && high != low)
            || (distance == 1 && high.parent_hash != low.hash)
            || (distance > 0 && (high.hash == low.hash || high.timestamp_ms < low.timestamp_ms))
        {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        if high.number_or_slot > self.max_block(view) {
            let minimum_height = high.number_or_slot - self.max_age_blocks;
            let _ = QUOTE_PROGRESS.try_with(|p| {
                p.minimum_height.fetch_max(minimum_height, Ordering::Relaxed);
            });
            return Err(err("STATE_TOO_OLD"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Consistency {
    Head,
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OwnerObservation {
    snapshot_ref: SnapshotRef,
    observed_head: BlockRef,
    observed_at_ms: u64,
}

impl OwnerObservation {
    // All providers must agree on the child and each reported height.
    // When HEAD moves, require the observable parent links. The floor is
    // evidence from the previous attempt, never a result for this one.
    fn strongest(mut replies: Vec<Self>, floor: Option<&Self>) -> Option<Self> {
        replies.sort_unstable_by_key(|r| (r.observed_head.number_or_slot, r.observed_at_ms));
        let mut previous = floor;
        for reply in &replies {
            if let Some(last) = previous {
                let prior = &last.observed_head;
                let next = &reply.observed_head;
                if reply.snapshot_ref != last.snapshot_ref
                    || (next != prior
                        && (next.chain_key != prior.chain_key
                            || !direct_child_height(prior, next)
                            || !parent_hash_matches(prior, next)
                            || next.hash == prior.hash
                            || next.timestamp_ms < prior.timestamp_ms))
                {
                    return None;
                }
            }
            previous = Some(reply);
        }
        replies.pop()
    }

    fn direct_child_of(&self, previous: &SnapshotRef, now: u64, max_age_ms: u64) -> bool {
        let child = &self.snapshot_ref;
        direct_child_snapshot(previous, child)
            && now.saturating_sub(child.block.timestamp_ms) <= max_age_ms
            && check_live_quote_clock(child.block.timestamp_ms, now).is_ok()
            && self.covers(child, now, max_age_ms)
    }

    fn covers(&self, snapshot: &SnapshotRef, now: u64, max_age_ms: u64) -> bool {
        let owner = &self.snapshot_ref;
        let head = &self.observed_head;
        let solana = owner.block.chain_key.starts_with("solana:");
        let hash_valid = |hash: &str| {
            if solana {
                return xone_domain::raydium::validate_pubkey(hash).is_ok();
            }
            hash.len() == 66
                && hash.starts_with("0x")
                && hash.as_bytes()[2..]
                    .iter()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
        };
        owner == snapshot
            && head.chain_key == owner.block.chain_key
            && hash_valid(&owner.block.hash)
            && hash_valid(&head.hash)
            && hash_valid(&head.parent_hash)
            && head.hash != head.parent_hash
            && head.timestamp_ms >= owner.block.timestamp_ms
            && match head.number_or_slot.checked_sub(owner.block.number_or_slot) {
                None => false,
                Some(0) => head == &owner.block,
                Some(1) => head.parent_hash == owner.block.hash,
                // Solana can skip slots, and only the parser knows parentSlot.
                Some(_) => {
                    head.hash != owner.block.hash
                        && (solana || head.parent_hash != owner.block.hash)
                }
            }
            && self.observed_at_ms <= now.saturating_add(30_000)
            && now.saturating_sub(self.observed_at_ms) <= max_age_ms
            && head.timestamp_ms <= self.observed_at_ms.saturating_add(30_000)
    }
}

fn parent_hash_matches(parent: &BlockRef, child: &BlockRef) -> bool {
    child.parent_hash == parent.hash
        && (!parent.chain_key.starts_with("solana:") || (!parent.hash.is_empty() && !child.hash.is_empty()))
}

fn direct_child_height(parent: &BlockRef, child: &BlockRef) -> bool {
    if parent.chain_key.starts_with("solana:") {
        child.number_or_slot > parent.number_or_slot
    } else {
        parent.number_or_slot.checked_add(1) == Some(child.number_or_slot)
    }
}

pub(super) fn direct_child_snapshot(parent: &SnapshotRef, child: &SnapshotRef) -> bool {
    parent.journal_seq.checked_add(1) == Some(child.journal_seq)
        && direct_child_height(&parent.block, &child.block)
        && (!parent.block.chain_key.starts_with("solana:")
            || ((child.online_generation == parent.online_generation
                || parent.online_generation.checked_add(1) == Some(child.online_generation))
                && parent_hash_matches(&parent.block, &child.block)))
        && is_forward_refresh(parent, child, false)
}

fn is_forward_refresh(
    previous: &SnapshotRef,
    current: &SnapshotRef,
    continuous_handoff: bool,
) -> bool {
    let advance = current
        .block
        .number_or_slot
        .saturating_sub(previous.block.number_or_slot);
    advance > 0
        && current.block.chain_key == previous.block.chain_key
        && current.block.hash != previous.block.hash
        && current.block.timestamp_ms >= previous.block.timestamp_ms
        && (advance != 1 || current.block.parent_hash == previous.block.hash)
        && current.owner_service == previous.owner_service
        && current.owner_assignment_version == previous.owner_assignment_version
        && (current.writer_epoch == previous.writer_epoch || continuous_handoff)
        && current.canonical_epoch == previous.canonical_epoch
        && current.scope_hash == previous.scope_hash
        && current.adapter_set_hash == previous.adapter_set_hash
        && current.schema_version == previous.schema_version
        && current.online_generation >= previous.online_generation
        && current.journal_seq > previous.journal_seq
}

impl Api {
    async fn initial_quote_view(&self, chain: &str, deadline: Instant) -> Result<Arc<QuoteView>> {
        let now = Instant::now();
        let until = now + (deadline.saturating_duration_since(now) / 2).min(Duration::from_millis(150));
        self.view_until_retry(chain, until, None).await
    }

    async fn view_until_retry(
        &self,
        chain: &str,
        until: Instant,
        target: Option<(&SnapshotRef, &OwnerObservation)>,
    ) -> Result<Arc<QuoteView>> {
        // Subscribe before acquisition so publication between the failed read
        // and parking cannot lose a notification. Never wait on a later poll.
        let (mut retry, unavailable, _hint, _initial) = {
            let Some(attempt) = self.chain_sync.get(chain).and_then(ChainSync::active_retry) else {
                return self.acquire_quote_view(chain);
            };
            let retry = attempt.published.subscribe();
            let unavailable = match self.acquire_quote_view(chain) {
                Err(error) if error.0 == "CHAIN_NOT_READY" => error,
                result => return result,
            };
            let hint = target.and_then(|(parent, child)| {
                self.child_sync(chain)?;
                let max_age = self.config.config.state_age_ms(chain);
                (until > Instant::now()
                    && child.direct_child_of(parent, now_ms(), max_age))
                    .then(|| attempt.hints.hint_child(parent, until))
            });
            // Never hold the sender across the await. Cancellation of the
            // background retry must immediately release its subscribers.
            let initial = (target.is_none() && self.child_sync(chain).is_some() && until > Instant::now())
                .then(|| attempt.wait_initial(until));
            (retry, unavailable, hint, initial)
        };
        if until <= Instant::now()
            || !matches!(tokio::time::timeout_at(until.into(), retry.changed()).await, Ok(Ok(())))
            || Instant::now() >= until
        {
            return Err(unavailable);
        }
        let view = self.acquire_quote_view(chain)?;
        if !retry.borrow().ptr_eq(&Arc::downgrade(&view))
            || target.is_some_and(|(_, child)| child.snapshot_ref != view.reference)
        {
            return Err(unavailable);
        }
        self.check_view(&view)?;
        Ok(view)
    }

    #[cfg(test)]
    pub(super) async fn quote_with_current_view<F>(
        &self,
        chain: &str,
        admission: Admission<'_>,
        pair: Option<(&str, &str, xone_routing::Budget)>,
        quote: impl FnMut(Arc<QuoteView>, Instant, scope_recovery::Quality) -> F,
    ) -> Result<Value>
    where
        F: std::future::Future<Output = Result<Value>>,
    {
        self.quote_with_current_view_keyed(chain, admission, pair, || Ok(None), quote).await
    }

    pub(super) async fn quote_with_current_view_keyed<F>(
        &self,
        chain: &str,
        admission: Admission<'_>,
        pair: Option<(&str, &str, xone_routing::Budget)>,
        queue_key: impl Fn() -> Result<Option<String>>,
        mut quote: impl FnMut(Arc<QuoteView>, Instant, scope_recovery::Quality) -> F,
    ) -> Result<Value>
    where
        F: std::future::Future<Output = Result<Value>>,
    {
        let deadline =
            Instant::now() + Duration::from_millis(self.config.config.api.quote_timeout_ms);
        let mut view_time = quote_metrics::Stage::View.start();
        let mut view = self.initial_quote_view(chain, deadline).await?;
        let mut refresh_retried = false;
        let progress = Arc::new(QuoteProgress::default());
        let mut wait_left = Duration::from_millis(self.config.config.api.quote_queue_wait_ms);
        let mut outcome = QueueOutcome::default();
        loop {
            quote_trace::view_attempt();
            // A retry can acquire a checkpoint from another source. Check
            // the pinned view before either cache lookup or computation.
            if !admission.allows_source(&view.source) {
                return Err(err("TENANT_POLICY_DENIED"));
            }
            // Recovery can advance the view or race a normal journal update.
            // Keep a lightweight fence for the same one-retry policy in either
            // case, without pinning the old bank while the owner is publishing.
            let prepared = match pair.filter(|_| self.scope_recovery.contains_key(chain)) {
                Some(pair) => {
                    let fence = (view.reference.clone(), view.writer_continuity());
                    self.ensure_quote_scope(view, pair, deadline).await.map_err(|e| (e, fence))
                }
                None => Ok((view, scope_recovery::Quality::default())),
            };
            drop(view_time);
            let (result, (previous, lineage)) = match prepared {
                Ok((ready, scope)) => {
                    if !admission.allows_source(&ready.source) {
                        return Err(err("TENANT_POLICY_DENIED"));
                    }
                    if progress.owner_child.get().is_some_and(|child| child.snapshot_ref != ready.reference) {
                        return Err(err("QUOTE_HEAD_UNAVAILABLE"));
                    }
                    let retained = scope.retained();
                    let truncated = scope.truncated;
                    let previous = progress.fees.snapshot();
                    let result = QUOTE_PROGRESS
                        .scope(progress.clone(), quote(ready.clone(), deadline, scope))
                        .await;
                    let _checks = quote_metrics::Stage::FinalChecks.start();
                    if (retained || truncated) && matches!(&result, Err(error)
                        if error.0 == "NO_ROUTE" || exact_out::missing_state(error))
                    {
                        return Err(err(if truncated { "BUDGET_EXHAUSTED" } else { "CHAIN_NOT_READY" }));
                    }
                    // Cache publication, retirement and response construction can
                    // outlive the view or plan. Fence hits and estimates here too.
                    // Consume the marker even if a forward refresh retries.
                    let published = progress.published.swap(false, Ordering::Relaxed);
                    let result = result.and_then(|mut response| {
                        let plan = response.get("quoteId").is_some();
                        if plan {
                            self.check_quote_prices(&response)?;
                        }
                        // A checkpoint may change the source and gaps without
                        // changing the reference or invalidating its graph.
                        let (current, now) = self.checked_current_view(&ready)?;
                        if !admission.allows_source(&current.source) {
                            return Err(err("TENANT_POLICY_DENIED"));
                        }
                        if retained && current.reference != ready.reference {
                            return Err(err("CHAIN_NOT_READY"));
                        }
                        // A normal commit can advance the local height between
                        // the HEAD read and returning a plan or an estimate.
                        if current.reference.block != ready.reference.block {
                            if let Some(policy) = response.get("statePolicy") {
                                let policy = StatePolicy::deserialize(policy)
                                    .map_err(|_| err("INVALID_STATE_POLICY"))?;
                                let observed = BlockRef::deserialize(&response["observedHead"])
                                    .map_err(|_| err("QUOTE_HEAD_UNAVAILABLE"))?;
                                policy.check_heads(&ready, &observed, &current.reference.block)?;
                            }
                        }
                        if plan
                            && response["validity"]["expiresAtMs"].as_u64().is_none_or(|t| t <= now)
                        {
                            return Err(err("QUOTE_EXPIRED"));
                        }
                        // Newly published plans already recorded the age in their
                        // evidence. Only refresh estimates and reused responses.
                        if !published {
                            if let Some(age) = response.get_mut("stateAgeMs") {
                                *age = now.saturating_sub(ready.reference.block.timestamp_ms).into();
                            }
                        }
                        if Instant::now() >= deadline {
                            return Err(err("BUDGET_EXHAUSTED"));
                        }
                        // Only annotate the returned copy. A cache hit retains its
                        // producer's view-specific evidence without spending again.
                        if previous != (0, 0) {
                            if let Some(ranking) = response.pointer_mut("/quality/costRanking")
                                .filter(|ranking| ranking.is_object())
                            {
                                let (simulations, templates) = progress.fees.snapshot();
                                ranking["requestAttempts"] = json!({
                                    "previousSimulationPlans": previous.0,
                                    "simulationPlans": simulations,
                                    "previousOpTemplates": previous.1,
                                    "opTemplates": templates,
                                    "reused": !published,
                                });
                            }
                        }
                        Ok(response)
                    });
                    if let Ok(response) = &result {
                        if let Some(id) = response.get("quoteId") {
                            self.observe_successful_quote(&ready, response);
                            if published {
                                let event = if response["kind"] == "EXACT_OUT" {
                                    "exact_out_quote_completed"
                                } else {
                                    "quote_completed"
                                };
                                self.logger.event("info", event, json!({
                                    "quote_id":id, "chain_key":chain, "quote_view_id":ready.view_id,
                                    "graph_version":ready.graph_version,
                                    "canonical_epoch":ready.reference.canonical_epoch,
                                    "online_generation":ready.reference.online_generation,
                                    "economic_policy_hash":self.config.economic_hash,
                                    "verification":response["verification"]["level"],
                                }));
                            }
                        }
                        return result;
                    }
                    (result, (ready.reference.clone(), ready.writer_continuity()))
                }
                Err((error, fence)) => (Err(error), fence),
            };
            // The attempt future, view and flight locks have all been dropped.
            // Discard any unused reservation even if scope preparation failed.
            if self.quote_queue.is_some() {
                let capacity = progress.replace_capacity(AttemptCapacity::Idle);
                if let (AttemptCapacity::Blocked(scope), Err(error)) = (capacity, &result) {
                    if error.0 == "RATE_LIMITED" {
                        let reserved = self.wait_for_quote_capacity(
                            chain, deadline, &mut wait_left, scope, queue_key()?, &mut outcome,
                        ).await?;
                        view_time = quote_metrics::Stage::View.start();
                        let current = self.initial_quote_view(chain, deadline).await;
                        if Instant::now() >= deadline {
                            return Err(err("BUDGET_EXHAUSTED"));
                        }
                        view = current?;
                        if let Some(reserved) = reserved {
                            progress.replace_capacity(AttemptCapacity::Reserved(reserved));
                        }
                        continue;
                    }
                }
            }
            view_time = quote_metrics::Stage::View.start();
            if !refresh_retried
                && matches!(&result, Err(error)
                    if matches!(error.0.as_str(), "SNAPSHOT_REORGED" | "QUOTE_STATE_CHANGED"))
            {
                // Release our failed attempt before requesting another version,
                // including when the configured budget allows a single view.
                let current = match self.acquire_quote_view(chain) {
                    Ok(current) => current,
                    Err(error) if error.0 == "CHAIN_NOT_READY" => return result,
                    Err(error) => return Err(error),
                };
                if !is_forward_refresh(&previous, &current.reference, false)
                    || Instant::now() >= deadline
                {
                    return result;
                }
                refresh_retried = true;
                self.metrics.refresh_retries.fetch_add(1, Ordering::Relaxed);
                view = current;
                continue;
            }
            if refresh_retried {
                return result;
            }
            let target = match &result {
                Err(error) if error.0 == "STATE_TOO_OLD" => None,
                Err(error) if error.0 == "QUOTE_HEAD_UNAVAILABLE" => {
                    let Some(child) = progress.owner_child.get() else {
                        return result;
                    };
                    Some((&previous, child))
                }
                _ => return result,
            };
            // Allow at most half the remaining time for a locally lagging
            // replica. No owner polling and no view pinned during the wait.
            let (until, interval) = if target.is_some() {
                let now = Instant::now();
                let wait = (deadline.saturating_duration_since(now) / 2).min(Duration::from_millis(150));
                (now + wait, Duration::from_millis(10))
            } else {
                (deadline, Duration::from_millis(self.config.config.journal.poll_interval_ms.clamp(25, 100)))
            };
            let mut hint = None;
            loop {
                let now = Instant::now();
                if now >= until {
                    return result;
                }
                let current = if target.is_some() {
                    self.view_until_retry(chain, until, target).await?
                } else {
                    self.acquire_quote_view(chain)?
                };
                let changed = current.reference != previous;
                if changed && target.is_some_and(|(_, child)| child.snapshot_ref != current.reference) {
                    return result;
                }
                if changed
                    && !is_forward_refresh(
                        &previous,
                        &current.reference,
                        lineage.continues_to(&current),
                    )
                {
                    return Err(err("SNAPSHOT_REORGED"));
                }
                // Check fences even when the published snapshot hasn't moved.
                // Intermediate blocks below a known HEAD policy floor must not
                // consume the only retry. The final quote reads HEAD again.
                match self.check_view(&current) {
                    Ok(())
                        if changed
                            && current.reference.block.number_or_slot
                                >= progress.minimum_height.load(Ordering::Relaxed) =>
                    {
                        if Instant::now() >= until {
                            return result;
                        }
                        refresh_retried = true;
                        self.metrics.refresh_retries.fetch_add(1, Ordering::Relaxed);
                        view = current;
                        break;
                    }
                    Ok(()) => {
                        if !changed && target.is_some() && hint.is_none() {
                            if let Some(state) = self.child_sync(chain) {
                                hint = Some(state.live_hints.hint_child(&previous, until));
                            }
                        }
                    }
                    Err(error) if error.0 == "STATE_TOO_OLD" => {}
                    Err(error) => return Err(error),
                }
                drop(current);
                // Leave room for another observation and calculation even if
                // the remaining budget is shorter than the journal interval.
                let now = Instant::now();
                let remaining = until.saturating_duration_since(now);
                let delay = (remaining / 4).clamp(Duration::from_millis(1), interval);
                tokio::time::sleep_until((now + delay).min(until).into()).await;
            }
        }
    }

    pub(super) async fn apply_state_policy(
        &self,
        view: &QuoteView,
        policy: Option<&StatePolicy>,
        deadline: Instant,
        response: &mut Value,
    ) -> Result<()> {
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let max_block = if let Some(policy) = policy {
            let (observation, age) = self
                .state_policy_observation(view, policy, deadline)
                .await?;
            response["statePolicy"] = json!(policy);
            response["observedHead"] = json!(observation.observed_head);
            response["observedAtMs"] = observation.observed_at_ms.into();
            response["stateAgeBlocks"] = age.into();
            Some(policy.max_block(view))
        } else {
            response["observedHead"] = Value::Null;
            response["observedAtMs"] = Value::Null;
            response["stateAgeBlocks"] = Value::Null;
            None
        };
        // Estimates have no execution validity. A HEAD observation establishes
        // freshness, not finality. Recompute age even when reusing a plan.
        if let Some(validity) = response.get_mut("validity") {
            validity["maxBlock"] = json!(max_block);
        }
        response["finality"] = json!("UNKNOWN");
        response["stateAgeMs"] = now_ms()
            .saturating_sub(view.reference.block.timestamp_ms)
            .into();
        Ok(())
    }

    pub(super) async fn check_cached_state_policy(
        &self,
        view: &QuoteView,
        quote: &Value,
        deadline: Instant,
    ) -> Result<()> {
        if let Some(policy) = quote.get("statePolicy") {
            let policy =
                StatePolicy::deserialize(policy).map_err(|_| err("INVALID_STATE_POLICY"))?;
            self.state_policy_observation(view, &policy, deadline)
                .await?;
            // Fetching HEAD can outlive the plan, even if the observed height
            // is still in range. Prepared Solana results use their own clock.
            if let Some(validity) = quote.get("validity") {
                if validity["maxBlock"] != policy.max_block(view) {
                    return Err(err("QUOTE_EXECUTION_BINDING_MISMATCH"));
                }
                if validity["expiresAtMs"].as_u64().is_none_or(|t| t <= now_ms()) {
                    return Err(err("QUOTE_EXPIRED"));
                }
            }
        }
        Ok(())
    }

    async fn state_policy_observation(
        &self,
        view: &QuoteView,
        policy: &StatePolicy,
        deadline: Instant,
    ) -> Result<(OwnerObservation, u64)> {
        let observation = {
            let _timer = quote_metrics::Stage::OwnerHead.start();
            self.read_policy_head(view, policy.consistency, deadline).await?
        };
        let (current, _) = self.checked_current_view(view)?;
        policy.check_heads(view, &observation.observed_head, &current.reference.block)?;
        let age = observation.observed_head.number_or_slot - view.reference.block.number_or_slot;
        Ok((observation, age))
    }

    async fn read_policy_head(
        &self,
        view: &QuoteView,
        consistency: Consistency,
        deadline: Instant,
    ) -> Result<OwnerObservation> {
        let chain = &view.reference.block.chain_key;
        if !chain.starts_with("evm:") && !chain.starts_with("solana:") {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        let endpoint = match consistency {
            Consistency::Head => "quote-head",
        };
        let paths: Vec<_> = self
            .config
            .config
            .journal
            .source_urls
            .iter()
            .map(|source| {
                (
                    source.clone(),
                    format!(
                        "{}/internal/chains/{chain}/{endpoint}",
                        source.trim_end_matches('/')
                    ),
                )
            })
            .collect();
        let max_age_ms = self.config.config.state_age_ms(chain);
        let collect = async {
            let single = paths.len() == 1;
            // Leave room for the child refresh and final checks when a
            // fallback stalls. All attempts share this one absolute cutoff.
            let now = Instant::now();
            let cutoff = if single {
                deadline
            } else {
                now + deadline.saturating_duration_since(now) / 2
            };
            let mut attempts = stream::iter(paths)
                .map(|(source, path)| async move {
                    let bytes = self
                        .fetch_raw_limited(super::StateEndpoint::OwnerHead(&source, cutoff), &path, 4096)
                        .await
                        .ok()?;
                    serde_json::from_slice::<OwnerObservation>(&bytes).ok()
                })
                .buffer_unordered(4);
            let floor = QUOTE_PROGRESS.try_with(|p| p.owner_child.get().cloned()).ok().flatten();
            let mut replies = Vec::new();
            loop {
                let Some(result) = (if single {
                    attempts.next().await
                } else {
                    tokio::time::timeout_at(cutoff.into(), attempts.next()).await.ok().flatten()
                }) else { break };
                let Some(observation) = result else { continue };
                let now = now_ms();
                if observation.covers(&view.reference, now, max_age_ms) {
                    if single && floor.is_none() {
                        return Ok(observation);
                    }
                    replies.push(observation);
                } else if observation.direct_child_of(&view.reference, now, max_age_ms) {
                    replies.push(observation);
                }
            }
            drop(attempts);
            // Ignore an older publication only when its head is the pinned
            // block or exactly the known child. Forks must still fail closed.
            if floor.is_none() {
                if let Some(child) = replies.iter().find(|r| r.snapshot_ref != view.reference)
                    .map(|r| r.snapshot_ref.block.clone())
                {
                    replies.retain(|r| r.snapshot_ref != view.reference
                        || (r.observed_head != view.reference.block && r.observed_head != child));
                }
            }
            if let Some(next) = OwnerObservation::strongest(replies, floor.as_ref()) {
                let now = now_ms();
                if next.covers(&view.reference, now, max_age_ms) {
                    return Ok(next);
                }
                if floor.is_none() && next.direct_child_of(&view.reference, now, max_age_ms) {
                    let _ = QUOTE_PROGRESS.try_with(|p| p.owner_child.set(next));
                }
            }
            Err(err("QUOTE_HEAD_UNAVAILABLE"))
        };
        tokio::time::timeout_at(deadline.into(), collect)
            .await
            .map_err(|_| err("BUDGET_EXHAUSTED"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evm_snapshot::{snapshot, CHAIN};

    fn single_view_api() -> Api {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        Api::with_quote_view_budget(
            config,
            QuoteViewBudget {
                per_chain_views: 1,
                ..Default::default()
            },
        )
        .unwrap()
    }

    async fn cached_head_check(expire_during_read: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(snapshot(1)).unwrap();
        let view = api.replica.view(CHAIN).unwrap();
        let reference = view.reference.clone();
        let owner = axum::Router::new().route(
            &format!("/internal/chains/{CHAIN}/quote-head"),
            axum::routing::get(move || {
                let reference = reference.clone();
                async move {
                    // Keep the head in range. Only the plan clock advances.
                    if expire_during_read {
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                    axum::Json(json!({
                        "snapshotRef":reference, "observedHead":reference.block,
                        "observedAtMs":now_ms()
                    }))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
        let deadline = Instant::now() + Duration::from_secs(5);
        let quote = json!({
            "statePolicy": {"consistency":"HEAD","maxAgeBlocks":1},
            "validity": {
                "maxBlock": view.reference.block.number_or_slot + if expire_during_read { 1 } else { 2 },
                "expiresAtMs": now_ms() + if expire_during_read { 100 } else { 60_000 },
            },
        });
        let result = api.check_cached_state_policy(&view, &quote, deadline).await;
        server.abort();
        result.unwrap_err().0
    }

    #[tokio::test]
    async fn final_head_check_retries_estimates_and_plans_after_a_local_commit() {
        for plan in [false, true] {
            let api = single_view_api();
            let old = snapshot(1);
            let mut next = snapshot(2);
            next.reference.online_generation = old.reference.online_generation;
            next.reference.block.number_or_slot = old.reference.block.number_or_slot + 1;
            api.replica.install_baseline(old).unwrap();
            let mut attempts = 0;
            let body = api.quote_with_current_view(CHAIN, Admission::Admin, None, |view, _, _| {
                attempts += 1;
                let mut body = json!({
                    "observedHead":view.reference.block,
                    "statePolicy":{"consistency":"HEAD","maxAgeBlocks":0}
                });
                if plan {
                    body["quoteId"] = json!("plan");
                    body["validity"] = json!({
                        "expiresAtMs":now_ms()+60_000,
                        "maxBlock":view.reference.block.number_or_slot
                    });
                }
                if attempts == 1 {
                    api.replica.apply(xone_domain::Record {
                        reference: next.reference.clone(),
                        kind: "BLOCK_COMMIT".into(),
                        record_id: xone_domain::hash(&next.reference).unwrap(),
                        payload_hash: xone_domain::hash(&next.pools).unwrap(),
                        pools: next.pools.clone(),
                        normalized_facts: None,
                    }).unwrap();
                    assert!(view.is_valid());
                }
                std::future::ready(Ok(body))
            }).await.unwrap();
            assert_eq!(attempts, 2);
            assert_eq!(body["observedHead"], json!(next.reference.block));
        }
    }

    #[tokio::test]
    async fn solana_quote_keeps_distant_confirmed_head_after_local_commit() {
        let api = single_view_api();
        let mut bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json"),
        ).unwrap();
        bank.reference.block.timestamp_ms = now_ms();
        let mut observed = bank.reference.block.clone();
        observed.number_or_slot += 32;
        observed.parent_hash = bs58::encode([31; 32]).into_string();
        observed.hash = bs58::encode([32; 32]).into_string();
        api.replica.install_baseline(bank).unwrap();

        let mut attempts = 0;
        let body = api.quote_with_current_view(&observed.chain_key, Admission::Admin, None, |view, _, _| {
            attempts += 1;
            // Commit the next local block between observing HEAD and the final quote checks.
            let mut next = view.reference.clone();
            next.block.number_or_slot += 1;
            next.block.parent_hash = view.reference.block.hash.clone();
            next.block.hash = bs58::encode([4; 32]).into_string();
            next.journal_seq += 1;
            api.replica.apply(xone_domain::Record {
                record_id: xone_domain::hash(&next).unwrap(),
                reference: next,
                kind: "BLOCK_COMMIT".into(),
                payload_hash: xone_domain::hash(&*view.pools).unwrap(),
                pools: (*view.pools).clone(),
                normalized_facts: None,
            }).unwrap();
            std::future::ready(Ok(json!({
                "observedHead":observed,
                "statePolicy":{"consistency":"HEAD","maxAgeBlocks":32}
            })))
        }).await.unwrap();
        assert_eq!(attempts, 1);
        assert_eq!(body["observedHead"], json!(observed));
    }

    #[tokio::test]
    async fn local_head_conflicts_fail_even_within_the_age_limit() {
        let api = single_view_api();
        api.replica.install_baseline(snapshot(1)).unwrap();
        let view = api.replica.view(CHAIN).unwrap();
        let policy = StatePolicy { consistency: Consistency::Head, max_age_blocks: 3 };
        let mut local = snapshot(2).reference.block;
        local.number_or_slot = view.reference.block.number_or_slot + 1;
        let mut observed = local.clone();
        observed.hash = format!("0x{:064x}", 9);
        for _ in 0..2 {
            for (a, b) in [(&local, &observed), (&observed, &local)] {
                assert_eq!(policy.check_heads(&view, a, b).unwrap_err().0, "QUOTE_HEAD_UNAVAILABLE");
            }
            observed.number_or_slot += 1;
        }
        observed.number_or_slot -= 1;
        observed.parent_hash = local.hash.clone();
        policy.check_heads(&view, &observed, &local).unwrap();
    }

    #[tokio::test]
    async fn cached_quote_expires_during_head_observation() {
        assert_eq!(cached_head_check(true).await, "QUOTE_EXPIRED");
    }

    #[tokio::test]
    async fn cached_quote_rejects_extended_max_block() {
        assert_eq!(cached_head_check(false).await, "QUOTE_EXECUTION_BINDING_MISMATCH");
    }

    #[test]
    fn owner_refresh_requires_a_fresh_direct_child_in_the_same_lineage() {
        let parent = snapshot(1).reference;
        let mut next = snapshot(2).reference;
        next.block.number_or_slot = parent.block.number_or_slot + 1;
        let now = now_ms();
        let valid = |child: SnapshotRef| OwnerObservation {
            observed_head: child.block.clone(),
            snapshot_ref: child,
            observed_at_ms: now,
        }.direct_child_of(&parent, now, 60_000);
        assert!(valid(next.clone()));
        for change in ["slot", "seq", "parent", "scope", "epoch", "writer", "owner", "clock", "hash"] {
            let mut child = next.clone();
            match change {
                "slot" => child.block.number_or_slot += 1,
                "seq" => child.journal_seq += 1,
                "parent" => child.block.parent_hash = format!("0x{:064x}", 9),
                "scope" => child.scope_hash = "12".repeat(32),
                "epoch" => child.canonical_epoch += 1,
                "writer" => child.writer_epoch += 1,
                "owner" => child.owner_assignment_version += 1,
                "clock" => child.block.timestamp_ms = now + 30_001,
                "hash" => child.block.hash.clear(),
                _ => unreachable!(),
            }
            assert!(!valid(child), "{change}");
        }
    }

    #[tokio::test]
    async fn solana_skipped_slots_require_a_linked_child_and_head() {
        let mut bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json"),
        ).unwrap();
        let now = now_ms();
        bank.reference.block.timestamp_ms = now;
        let parent = bank.reference.clone();
        let api = single_view_api();
        api.replica.install_baseline(bank).unwrap();
        let view = api.replica.view(&parent.block.chain_key).unwrap();
        let policy = StatePolicy { consistency: Consistency::Head, max_age_blocks: 20 };
        let observation = |reference: &SnapshotRef| OwnerObservation {
            snapshot_ref: reference.clone(),
            observed_head: reference.block.clone(),
            observed_at_ms: now,
        };
        for advance in [2, 7] {
            let mut child = parent.clone();
            child.block.number_or_slot += advance;
            child.block.parent_hash = parent.block.hash.clone();
            child.block.hash = bs58::encode([4; 32]).into_string();
            child.online_generation += 1;
            child.journal_seq += 1;
            let low = observation(&child);
            assert!(low.direct_child_of(&parent, now, 60_000));
            let mut same_generation = child.clone();
            same_generation.online_generation = parent.online_generation;
            assert!(direct_child_snapshot(&parent, &same_generation));
            let mut too_many_generations = child.clone();
            too_many_generations.online_generation = parent.online_generation + 2;
            assert!(!direct_child_snapshot(&parent, &too_many_generations));
            let mut backward_generation = child.clone();
            backward_generation.online_generation = parent.online_generation.saturating_sub(1);
            assert!(!direct_child_snapshot(&parent, &backward_generation));
            let mut missing = parent.clone();
            missing.block.hash.clear();
            let mut unlinked = child.clone();
            unlinked.block.parent_hash.clear();
            assert!(!direct_child_snapshot(&missing, &unlinked));
            for mutate in [
                |r: &mut SnapshotRef| r.block.parent_hash = bs58::encode([9; 32]).into_string(),
                |r: &mut SnapshotRef| r.block.hash = r.block.parent_hash.clone(),
                |r: &mut SnapshotRef| r.block.number_or_slot = 0,
                |r: &mut SnapshotRef| r.block.timestamp_ms -= 1,
                |r: &mut SnapshotRef| r.journal_seq += 1,
                |r: &mut SnapshotRef| r.scope_hash.push('x'),
                |r: &mut SnapshotRef| r.writer_epoch += 1,
                |r: &mut SnapshotRef| r.canonical_epoch += 1,
            ] {
                let mut wrong = child.clone();
                mutate(&mut wrong);
                assert!(!observation(&wrong).direct_child_of(&parent, now, 60_000));
            }
            let mut high = low.clone();
            high.observed_head.number_or_slot += advance;
            high.observed_head.parent_hash = child.block.hash.clone();
            high.observed_head.hash = bs58::encode([5; 32]).into_string();
            assert!(OwnerObservation::strongest(vec![high.clone()], Some(&low)).is_some());
            policy.check_heads(&view, &high.observed_head, &child.block).unwrap();
            policy.check_heads(&view, &high.observed_head, &parent.block).unwrap();
            high.observed_head.parent_hash = bs58::encode([6; 32]).into_string();
            assert!(OwnerObservation::strongest(vec![high.clone()], Some(&low)).is_none());
            // A confirmed head and a local Bank may have real blocks between them.
            policy.check_heads(&view, &high.observed_head, &child.block).unwrap();
            policy.check_heads(&view, &child.block, &high.observed_head).unwrap();
            high.observed_head.timestamp_ms -= 1;
            assert!(policy.check_heads(&view, &high.observed_head, &child.block).is_err());
            high.observed_head.timestamp_ms = now;
            for distance in [0, 1] {
                high.observed_head.number_or_slot = child.block.number_or_slot + distance;
                assert_eq!(
                    policy.check_heads(&view, &high.observed_head, &child.block).unwrap_err().0,
                    "QUOTE_HEAD_UNAVAILABLE",
                );
            }
            // A finalized RPC refresh can span several blocks in one journal entry.
            child.block.parent_hash = bs58::encode([9; 32]).into_string();
            assert!(is_forward_refresh(&parent, &child, false));
            assert!(!direct_child_snapshot(&parent, &child));
            let mut adjacent = child.clone();
            adjacent.block.number_or_slot = parent.block.number_or_slot + 1;
            assert!(!is_forward_refresh(&parent, &adjacent, false));
            assert!(!direct_child_snapshot(&parent, &adjacent));
            // A single local refresh can catch up across multiple journal commits.
            child.journal_seq += 1;
            child.online_generation += 1;
            assert!(is_forward_refresh(&parent, &child, false));
        }
    }

    #[tokio::test]
    async fn owner_child_wait_releases_view_and_rechecks_head_once() {
        for case in [
            "success", "different", "cancel", "timeout", "advanced", "missing",
            "regression", "fork", "forward", "suspended", "failed_retry", "wrong_retry",
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut api = single_view_api();
            Arc::make_mut(&mut api.config).config.journal.source_urls =
                vec![format!("http://{}", listener.local_addr().unwrap())];
            let old = snapshot(1);
            let mut next = snapshot(2);
            next.reference.block.number_or_slot = old.reference.block.number_or_slot + 1;
            api.replica.install_baseline(old).unwrap();
            let calls = Arc::new(AtomicU64::new(0));
            let owner = axum::Router::new().route(
                &format!("/internal/chains/{CHAIN}/quote-head"),
                axum::routing::get({
                    let calls = calls.clone();
                    let reference = next.reference.clone();
                    move || {
                        let count = calls.fetch_add(1, Ordering::Relaxed);
                        let mut reference = reference.clone();
                        async move {
                            if case == "missing" {
                                return axum::Json(json!({"error":"QUOTE_HEAD_UNAVAILABLE"}));
                            }
                            if count > 0 && case == "advanced" {
                                reference.journal_seq += 1;
                                reference.block.number_or_slot += 1;
                                reference.block.parent_hash = reference.block.hash.clone();
                                reference.block.hash = format!("0x{:064x}", 7);
                            }
                            let mut head = reference.block.clone();
                            if case == "fork"
                                || (case == "regression" && count == 0)
                                || (case == "forward" && count > 0)
                            {
                                head.number_or_slot += 1;
                                head.parent_hash = reference.block.hash.clone();
                                let hash = if case == "fork" && count > 0 { 9 } else { 8 };
                                head.hash = format!("0x{hash:064x}");
                            }
                            axum::Json(json!({"snapshotRef":reference, "observedHead":head,
                                             "observedAtMs":now_ms()}))
                        }
                    }
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
            let api = &api;
            let mut deadline = None;
            let observed = tokio::sync::Notify::new();
            let signal = &observed;
            let mut quote = Box::pin(api.quote_with_current_view(
                CHAIN, Admission::Admin, None, |view, until, _| {
                    if let Some(first) = deadline.replace(until) {
                        assert_eq!(until, first);
                    }
                    async move {
                        let mut body = json!({"snapshotRef":view.reference});
                        let policy = StatePolicy {
                            consistency: Consistency::Head,
                            max_age_blocks: u64::from(matches!(case, "forward" | "fork")),
                        };
                        let result = api.apply_state_policy(&view, Some(&policy), until, &mut body).await;
                        signal.notify_one();
                        result.map(|_| body)
                    }
                },
            ));
            if case != "missing" {
                tokio::select! {
                    biased;
                    result = &mut quote => panic!("{case}: expected pending quote: {result:?}"),
                    _ = observed.notified() => {}
                }
            }
            if matches!(case, "suspended" | "failed_retry" | "wrong_retry") {
                api.replica.suspend(CHAIN);
                let attempt = api.chain_sync[CHAIN].begin_baseline_retry();
                tokio::select! {
                    result = &mut quote => panic!("did not join the active retry: {result:?}"),
                    _ = async {
                        while attempt.published.receiver_count() == 0 {
                            tokio::task::yield_now().await;
                        }
                    } => {}
                }
                if case == "failed_retry" {
                    drop(attempt);
                    let later = api.chain_sync[CHAIN].begin_baseline_retry();
                    api.replica.install_baseline(next.clone()).unwrap();
                    later.published.send_replace(Arc::downgrade(&api.replica.view(CHAIN).unwrap()));
                } else {
                    if case == "wrong_retry" {
                        next.reference.block.hash = format!("0x{:064x}", 8);
                    }
                    api.replica.install_baseline(next.clone()).unwrap();
                    attempt.published.send_replace(Arc::downgrade(&api.replica.view(CHAIN).unwrap()));
                }
            } else if case == "different" {
                next.reference.block.hash = format!("0x{:064x}", 8);
                api.replica.install_baseline(next.clone()).unwrap();
            } else if !matches!(case, "missing" | "timeout") {
                api.replica.install_baseline(next.clone()).unwrap();
            }
            if case == "cancel" {
                drop(quote);
            } else if matches!(case, "failed_retry" | "wrong_retry") {
                assert_eq!(quote.await.unwrap_err().0, "CHAIN_NOT_READY");
            } else if matches!(case, "success" | "forward" | "suspended") {
                let body = quote.await.unwrap();
                assert_eq!(body["snapshotRef"], json!(next.reference));
                if case == "forward" {
                    assert_eq!(body["observedHead"]["parent_hash"], next.reference.block.hash);
                    assert_eq!(body["stateAgeBlocks"], 1);
                } else {
                    assert_eq!(body["observedHead"], json!(next.reference.block));
                    assert_eq!(body["stateAgeBlocks"], 0);
                }
            } else {
                assert_eq!(quote.await.unwrap_err().0, "QUOTE_HEAD_UNAVAILABLE", "{case}");
            }
            server.abort();
            let retries = u64::from(matches!(
                case, "success" | "advanced" | "regression" | "fork" | "forward" | "suspended"
            ));
            assert_eq!(calls.load(Ordering::Relaxed), 1 + retries, "{case}");
            assert_eq!(api.metrics.refresh_retries.load(Ordering::Relaxed), retries);
            assert_eq!(api.replica.quote_view_stats(CHAIN).unwrap().chain_rejected, 0);
        }
    }

    #[test]
    fn quote_head_rejects_reused_hashes_and_allows_skipped_solana_slots() {
        for chain in [CHAIN, "solana:localnet"] {
            let solana = chain.starts_with("solana:");
            let hash = |n: u8| {
                if solana {
                    bs58::encode([n; 32]).into_string()
                } else {
                    format!("0x{n:064x}")
                }
            };
            let mut reference = snapshot(2).reference;
            reference.block.chain_key = chain.into();
            reference.block.parent_hash = hash(1);
            reference.block.hash = hash(2);
            let now = now_ms();
            let covers = |advance: u64, tip, parent| {
                let mut observed_head = reference.block.clone();
                observed_head.number_or_slot += advance;
                observed_head.hash = hash(tip);
                observed_head.parent_hash = hash(parent);
                OwnerObservation {
                    observed_head,
                    snapshot_ref: reference.clone(),
                    observed_at_ms: now,
                }
                .covers(&reference, now, 60_000)
            };
            assert!(covers(0, 2, 1));
            assert!(covers(1, 3, 2));
            assert!(covers(3, 4, 3));
            assert_eq!(covers(3, 4, 2), solana);
            assert!(!covers(1, 3, 4));
            assert!(!covers(3, 2, 3));
            assert!(!covers(3, 4, 4));
        }
    }

    #[test]
    fn owner_observation_cannot_return_a_head_below_the_pinned_view() {
        for chain in [CHAIN, "solana:localnet"] {
            let solana = chain.starts_with("solana:");
            let hash = |n: u8| {
                if solana {
                    bs58::encode([n; 32]).into_string()
                } else {
                    format!("0x{n:064x}")
                }
            };
            let mut reference = snapshot(2).reference;
            reference.block.chain_key = chain.into();
            reference.block.parent_hash = hash(1);
            reference.block.hash = hash(2);
            let now = now_ms();
            for offset in [-2_i8, -1, 0, 1, 2] {
                let mut head = reference.block.clone();
                if offset >= 0 {
                    head.number_or_slot += offset as u64;
                } else {
                    head.number_or_slot -= (-offset) as u64;
                }
                head.parent_hash = if offset == 0 {
                    reference.block.parent_hash.clone()
                } else if offset > 0 {
                    if offset == 1 || solana {
                        reference.block.hash.clone()
                    } else {
                        hash(9)
                    }
                } else {
                    hash(0)
                };
                head.hash = if offset == 0 {
                    reference.block.hash.clone()
                } else {
                    hash((3_i8 + offset).max(0) as u8)
                };
                let observation = OwnerObservation {
                    observed_head: head,
                    snapshot_ref: reference.clone(),
                    observed_at_ms: now,
                };
                assert_eq!(
                    observation.covers(&reference, now, 60_000),
                    offset >= 0,
                    "{chain} offset {offset}"
                );
            }
        }
    }

    #[test]
    fn child_head_selection_checks_all_sources_and_keeps_the_highest_binding() {
        let reference = snapshot(2).reference;
        let low = OwnerObservation {
            observed_head: reference.block.clone(),
            snapshot_ref: reference,
            observed_at_ms: now_ms(),
        };
        let mut high = low.clone();
        high.observed_head.number_or_slot += 1;
        high.observed_head.parent_hash = low.observed_head.hash.clone();
        high.observed_head.hash = format!("0x{:064x}", 7);
        for replies in [
            vec![high.clone(), low.clone()],
            vec![low.clone(), high.clone()],
            vec![high.clone(), high.clone()],
        ] {
            let selected = OwnerObservation::strongest(replies, None).unwrap();
            assert_eq!(selected.observed_head, high.observed_head);
            assert!(OwnerObservation::strongest(vec![low.clone()], Some(&selected)).is_none());
            assert!(OwnerObservation::strongest(Vec::new(), Some(&selected)).is_none());
            assert!(OwnerObservation::strongest(vec![high.clone()], Some(&selected)).is_some());
        }
        let mut fork = high.clone();
        fork.observed_head.hash = format!("0x{:064x}", 8);
        let mut other = high.clone();
        other.snapshot_ref.writer_epoch += 1;
        for conflict in [fork, other] {
            assert!(OwnerObservation::strongest(vec![high.clone(), conflict.clone()], None).is_none());
            assert!(OwnerObservation::strongest(vec![high.clone(), conflict], Some(&low)).is_none());
        }
        high.observed_head.parent_hash = format!("0x{:064x}", 9);
        assert!(OwnerObservation::strongest(vec![low.clone(), high.clone()], None).is_none());
        high.observed_head.parent_hash = low.observed_head.hash.clone();
        high.observed_head.number_or_slot += 1;
        assert!(OwnerObservation::strongest(vec![low, high], None).is_none());
    }

    #[tokio::test]
    async fn completed_plan_is_fenced_before_first_quote_milestones() {
        for (change, expected) in [
            ("barrier", "CHAIN_NOT_READY"),
            ("floor", "CHAIN_NOT_READY"),
            ("revoked", "SNAPSHOT_REORGED"),
            ("expired", "QUOTE_EXPIRED"),
            ("price", "NATIVE_VALUATION_QUOTE_PRICE_CHANGED"),
            ("deadline", "BUDGET_EXHAUSTED"),
        ] {
            let mut api = single_view_api();
            if change == "deadline" {
                Arc::make_mut(&mut api.config).config.api.quote_timeout_ms = 20;
            }
            api.replica.install_baseline(snapshot(1)).unwrap();
            let sync = &api.chain_sync[CHAIN];
            let result = api
                .quote_with_current_view(CHAIN, Admission::Admin, None, |view, deadline, _| {
                    let api = &api;
                    async move {
                        api.check_view(&view)?;
                        mark_plan_published();
                        let mut expires = now_ms() + 60_000;
                        let mut ranking = Value::Null;
                        match change {
                            "barrier" => sync.applying_barrier.store(true, Ordering::Release),
                            "floor" => sync.observed_revocation_seq.store(
                                view.reference.journal_seq,
                                Ordering::Release,
                            ),
                            "revoked" => api.replica.suspend(CHAIN),
                            "expired" => expires = now_ms(),
                            "price" => ranking = json!({"priceBookHash":"missing-revision"}),
                            "deadline" => tokio::time::sleep_until(deadline.into()).await,
                            _ => unreachable!(),
                        }
                        Ok(json!({
                            "quoteId":"published", "validity":{"expiresAtMs":expires},
                            "quality":{"costRanking":ranking},
                            "verification":{"level":"VERIFIED","success":true}
                        }))
                    }
                })
                .await;
            assert_eq!(result.unwrap_err().0, expected, "{change}");
            let status = api.recovery_status(CHAIN, None);
            assert!(status["first_successful_quote_ms"].is_null(), "{change}");
            assert!(status["first_verified_quote_ms"].is_null(), "{change}");
        }
    }

    #[tokio::test]
    async fn same_reference_source_refresh_requires_current_tenant_permission() {
        let api = single_view_api();
        let mut next = snapshot(1);
        api.replica.install_baseline(next.clone()).unwrap();
        let policy = xone_config::TenantPolicy {
            auth_token: "test".into(),
            allowed_sources: vec![next.source.clone()],
            allowed_chains: vec![CHAIN.into()],
            allowed_liquidity_sources: vec!["local-amm".into()],
            allowed_modes: vec!["EXACT_IN".into()],
            allowed_verifications: vec!["FAST".into()],
            quote_requests_per_minute: 1,
            quote_mode_requests_per_minute: None,
            simulation_requests_per_minute: 1,
        };
        let counters = Default::default();
        let admission = Admission::Tenant(&counters, &policy);
        next.source = "different-owner-source".into();
        let result = api
            .quote_with_current_view(CHAIN, admission, None, |view, _, _| {
                api.replica.restore_owner_checkpoint(next.clone()).unwrap();
                assert!(view.is_valid());
                std::future::ready(Ok(json!({"estimateOnly":true})))
            })
            .await;
        assert_eq!(result.unwrap_err().0, "TENANT_POLICY_DENIED");
    }

    #[tokio::test]
    async fn final_check_preserves_the_published_quote_observation() {
        let api = single_view_api();
        let mut bank = snapshot(1);
        bank.reference.block.timestamp_ms -= 5_000;
        api.replica.install_baseline(bank).unwrap();
        for kind in ["EXACT_IN", "EXACT_OUT"] {
            let recorded = json!({
                "kind":kind, "quoteId":"published", "stateAgeMs":4_999,
                "validity":{"expiresAtMs":now_ms() + 60_000}
            });
            let result = api
                .quote_with_current_view(CHAIN, Admission::Admin, None, |_, _, _| async {
                    mark_plan_published();
                    Ok(recorded.clone())
                })
                .await
                .unwrap();
            assert_eq!(result, recorded);
        }
    }

    #[tokio::test]
    async fn final_check_counts_valid_cache_hits_but_not_estimates() {
        let api = single_view_api();
        api.replica.install_baseline(snapshot(1)).unwrap();
        for estimate in [true, false] {
            let result = api.quote_with_current_view(CHAIN, Admission::Admin, None, |_, _, _| {
                std::future::ready(Ok(if estimate {
                    json!({"estimateOnly":true,"stateAgeMs":u64::MAX})
                } else {
                    json!({"quoteId":"hit","stateAgeMs":u64::MAX,
                        "validity":{"expiresAtMs":now_ms() + 60_000}})
                }))
            })
            .await
            .unwrap();
            assert!(result["stateAgeMs"].as_u64().unwrap() < u64::MAX);
            let status = api.recovery_status(CHAIN, None);
            assert_eq!(status["first_successful_quote_ms"].is_null(), estimate);
            assert!(status["first_verified_quote_ms"].is_null());
        }
    }

    fn assert_waiting<F: std::future::Future>(future: std::pin::Pin<&mut F>) {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(future.poll(&mut context).is_pending());
    }

    #[tokio::test]
    async fn suspended_solana_regular_poll_shares_only_its_own_publication() {
        tokio::time::timeout(Duration::from_secs(10), exercise_suspended_poll())
            .await.expect("suspended poll did not finish");
    }

    async fn exercise_suspended_poll() {
        let chain = "solana:localnet";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
        config.config.journal.request_timeout_ms = 2_000;
        let api = Api::new(config).unwrap();
        let state = api.child_sync(chain).unwrap();
        let mut bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json"),
        ).unwrap();
        bank.reference.block.timestamp_ms = now_ms();
        api.replica.install_baseline(bank.clone()).unwrap();
        let old = api.replica.view(chain).unwrap();
        let (send, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            axum::routing::get(move |headers: HeaderMap| {
                let (reply, response) = tokio::sync::oneshot::channel::<axum::response::Response>();
                let wait = headers.get("x-xone-wait-bank-ms")
                    .map(|v| v.to_str().unwrap().parse::<u64>().unwrap());
                send.send((wait, reply)).unwrap();
                async move { response.await.unwrap() }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let poll = || {
            let api = api.clone();
            tokio::spawn(async move {
                api.sync_chain(chain, Some(tokio::time::Instant::now() + Duration::from_secs(2))).await;
            })
        };
        let unavailable = || StatusCode::SERVICE_UNAVAILABLE.into_response();
        // The ordinary failure and its one early retry both see a 503.
        let lost = poll();
        for expected in [None, Some(100)] {
            let (wait, reply) = requests.recv().await.unwrap();
            assert_eq!(wait, expected);
            reply.send(unavailable()).unwrap();
        }
        lost.await.unwrap();
        assert!(!old.is_valid());
        assert!(state.active_retry().is_none());
        let until = Instant::now() + Duration::from_secs(2);
        assert_eq!(api.initial_quote_view(chain, until).await.err().unwrap().0, "CHAIN_NOT_READY");
        // Further 503s opt in the next tick, never an additional request.
        for success in [false, true] {
            let task = poll();
            let (wait, reply) = requests.recv().await.unwrap();
            assert_eq!(wait, Some(100));
            let quote = api.initial_quote_view(chain, until);
            tokio::pin!(quote);
            assert_waiting(quote.as_mut());
            if success {
                reply.send(Json(bank.clone()).into_response()).unwrap();
                let view = quote.await.unwrap();
                assert!(Arc::ptr_eq(&view, &api.replica.view(chain).unwrap()));
                assert!(!Arc::ptr_eq(&old, &view));
            } else {
                reply.send(unavailable()).unwrap();
                assert_eq!(quote.await.err().unwrap().0, "CHAIN_NOT_READY");
            }
            task.await.unwrap();
            assert!(requests.try_recv().is_err());
            assert!(state.active_retry().is_none());
            assert!(!old.is_valid());
        }
        // A manual sync consumes the old identity without enabling the wait.
        for manual in [false, true] {
            let current = api.replica.view(chain).unwrap();
            api.replica.suspend(chain);
            *state.lock.lock().await = Arc::downgrade(&current);
            let api2 = api.clone();
            let task = tokio::spawn(async move {
                let tick = (!manual).then(|| tokio::time::Instant::now() + Duration::from_secs(2));
                api2.sync_chain(chain, tick).await;
            });
            let (wait, reply) = requests.recv().await.unwrap();
            assert_eq!(wait, (!manual).then_some(100));
            reply.send(StatusCode::BAD_GATEWAY.into_response()).unwrap();
            task.await.unwrap();
            let next = poll();
            let (wait, reply) = requests.recv().await.unwrap();
            assert_eq!(wait, None);
            assert!(state.active_retry().is_none());
            reply.send(Json(bank.clone()).into_response()).unwrap();
            next.await.unwrap();
        }
        let current = api.replica.view(chain).unwrap();
        let identity = Arc::downgrade(&current);
        assert!(!api.same_suspended_owner(chain, state, &identity));
        api.replica.suspend(chain);
        assert!(api.same_suspended_owner(chain, state, &identity));
        assert!(!api.same_suspended_owner(chain, state, &Arc::downgrade(&old)));
        state.applying_barrier.store(true, Ordering::Release);
        assert!(!api.same_suspended_owner(chain, state, &identity));
        state.applying_barrier.store(false, Ordering::Release);
        state.observed_revocation_seq.store(current.reference.journal_seq, Ordering::Release);
        assert!(!api.same_suspended_owner(chain, state, &identity));
        server.abort();
    }

    #[tokio::test]
    async fn solana_skipped_slot_wait_binds_the_exact_published_child() {
        let chain = "solana:localnet";
        for matching in [true, false] {
            let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
            config.config.journal.source_urls.truncate(1);
            let api = Api::new(config).unwrap();
            let mut bank: Snapshot = serde_json::from_str(
                include_str!("../../../test/fixtures/solana/baseline.json"),
            ).unwrap();
            bank.reference.block.timestamp_ms = now_ms();
            let parent = bank.reference.clone();
            api.replica.install_baseline(bank.clone()).unwrap();
            api.replica.suspend(chain);
            let attempt = api.child_sync(chain).unwrap().begin_baseline_retry();
            bank.reference.block.number_or_slot += 5;
            bank.reference.block.parent_hash = parent.block.hash.clone();
            bank.reference.block.hash = bs58::encode([4; 32]).into_string();
            bank.reference.journal_seq += 1;
            bank.reference.online_generation += 1;
            let child = OwnerObservation {
                observed_head: bank.reference.block.clone(),
                snapshot_ref: bank.reference.clone(),
                observed_at_ms: now_ms(),
            };
            let until = Instant::now() + Duration::from_secs(30);
            let mut fork = child.clone();
            fork.snapshot_ref.block.parent_hash = bs58::encode([9; 32]).into_string();
            fork.observed_head = fork.snapshot_ref.block.clone();
            let mut invalid = Box::pin(api.view_until_retry(chain, until, Some((&parent, &fork))));
            assert_waiting(invalid.as_mut());
            assert!(attempt.hints.current().is_none());
            drop(invalid);
            let mut wait = Box::pin(api.view_until_retry(chain, until, Some((&parent, &child))));
            assert_waiting(wait.as_mut());
            assert!(attempt.hints.current().is_some());
            if !matching {
                bank.reference.block.number_or_slot += 1;
            }
            api.replica.install_baseline(bank).unwrap();
            attempt.published.send_replace(Arc::downgrade(&api.replica.view(chain).unwrap()));
            if matching {
                assert_eq!(wait.await.unwrap().reference, child.snapshot_ref);
            } else {
                assert_eq!(wait.await.err().unwrap().0, "CHAIN_NOT_READY");
            }
        }
    }

    #[tokio::test]
    async fn suspended_solana_retry_only_advances_for_its_live_child_waiter() {
        let chain = "solana:localnet";
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls.truncate(1);
        let api = Api::new(config).unwrap();
        let state = api.child_sync(chain).unwrap();
        let bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json")
        ).unwrap();
        let parent = bank.reference.clone();
        api.replica.install_baseline(bank).unwrap();
        api.replica.suspend(chain);
        let mut next = parent.clone();
        next.block.number_or_slot += 1;
        next.block.parent_hash = parent.block.hash.clone();
        next.block.hash = "11111111111111111111111111111114".into();
        next.block.timestamp_ms = now_ms();
        next.journal_seq += 1;
        next.online_generation += 1;
        let child = OwnerObservation {
            observed_head: next.block.clone(), snapshot_ref: next, observed_at_ms: now_ms(),
        };
        let until = Instant::now() + Duration::from_secs(3);
        let wake = tokio::time::Instant::now() + Duration::from_secs(30);
        let attempt = state.begin_baseline_retry();
        let mut timer = Box::pin(api.wait_for_retry(chain, state, &attempt, wake, wake));
        let mut initial = Box::pin(api.view_until_retry(chain, until, None));
        assert_waiting(initial.as_mut());
        assert_waiting(timer.as_mut());
        let mut wrong = parent.clone();
        wrong.writer_epoch += 1;
        let mut other = Box::pin(api.view_until_retry(chain, until, Some((&wrong, &child))));
        assert_waiting(other.as_mut());
        assert_waiting(timer.as_mut());
        for generation in [parent.online_generation - 1, parent.online_generation + 2] {
            let mut wrong_generation = child.clone();
            wrong_generation.snapshot_ref.online_generation = generation;
            let mut subscriber = Box::pin(api.view_until_retry(
                chain, until, Some((&parent, &wrong_generation)),
            ));
            assert_waiting(subscriber.as_mut());
            assert!(attempt.hints.current().is_none());
            assert_waiting(timer.as_mut());
        }
        let wait = || Box::pin(api.view_until_retry(chain, until, Some((&parent, &child))));
        let mut cancelled = wait();
        assert_waiting(cancelled.as_mut());
        drop(cancelled);
        assert_waiting(timer.as_mut());
        let mut first = wait();
        let mut second = wait();
        assert_waiting(first.as_mut());
        assert_waiting(second.as_mut());
        drop(first);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert_eq!(std::future::Future::poll(timer.as_mut(), &mut cx), std::task::Poll::Ready(true));
        drop(timer);
        assert!(state.live_hints.current().is_none());
        assert_waiting(second.as_mut());
        drop(attempt);
        assert_eq!(second.await.err().unwrap().0, "CHAIN_NOT_READY");

        // A Solana child may continue the current generation.  It must create
        // the same live-child retry hint as a generation-changing child.
        let same_generation_attempt = state.begin_baseline_retry();
        let same_generation_wake = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut same_generation_timer = Box::pin(api.wait_for_retry(
            chain,
            state,
            &same_generation_attempt,
            same_generation_wake,
            same_generation_wake,
        ));
        let mut same_generation_child = child.clone();
        same_generation_child.snapshot_ref.online_generation = parent.online_generation;
        let mut same_generation_wait = Box::pin(api.view_until_retry(
            chain,
            until,
            Some((&parent, &same_generation_child)),
        ));
        assert_waiting(same_generation_wait.as_mut());
        assert!(same_generation_attempt.hints.current().is_some());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert_eq!(
            std::future::Future::poll(same_generation_timer.as_mut(), &mut cx),
            std::task::Poll::Ready(true)
        );
        drop(same_generation_wait);
    }

    #[tokio::test]
    async fn suspended_solana_initial_waiters_only_advance_their_own_due_retry() {
        let chain = "solana:localnet";
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls.truncate(1);
        let api = Api::new(config).unwrap();
        let state = api.child_sync(chain).unwrap();
        let mut bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json"),
        ).unwrap();
        bank.reference.block.timestamp_ms = now_ms();
        api.replica.install_baseline(bank).unwrap();
        let previous = api.replica.view(chain).unwrap();
        *state.lock.try_lock().unwrap() = Arc::downgrade(&previous);
        api.replica.suspend(chain);
        let until = Instant::now() + Duration::from_secs(5);
        let due = tokio::time::Instant::now();
        let wake = due + Duration::from_secs(30);
        let attempt = state.begin_baseline_retry();
        let mut timer = Box::pin(api.wait_for_retry(chain, state, &attempt, wake, due));
        assert_waiting(timer.as_mut());
        let _expired = attempt.wait_initial(Instant::now());
        assert_waiting(timer.as_mut());
        let wait = || Box::pin(api.view_until_retry(chain, until, None));
        let mut cancelled = wait();
        assert_waiting(cancelled.as_mut());
        assert!(attempt.has_initial_waiter());
        drop(cancelled);
        assert!(!attempt.has_initial_waiter());
        assert_waiting(timer.as_mut());

        let mut first = wait();
        let mut second = wait();
        assert_waiting(first.as_mut());
        assert_waiting(second.as_mut());
        drop(first);
        assert!(attempt.has_initial_waiter());
        let mut early = Box::pin(api.wait_for_retry(
            chain, state, &attempt, wake, due + Duration::from_secs(10),
        ));
        assert_waiting(early.as_mut());
        drop(early);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert_eq!(std::future::Future::poll(timer.as_mut(), &mut cx), std::task::Poll::Ready(true));
        drop(timer);
        drop(attempt);
        assert_eq!(second.await.err().unwrap().0, "CHAIN_NOT_READY");

        for case in ["barrier", "revoked", "lock", "replaced", "identity"] {
            let attempt = state.begin_baseline_retry();
            let mut subscriber = wait();
            assert_waiting(subscriber.as_mut());
            state.applying_barrier.store(case == "barrier", Ordering::Release);
            let floor = if case == "revoked" { previous.reference.journal_seq } else { 0 };
            state.observed_revocation_seq.store(floor, Ordering::Release);
            let _lock = (case == "lock").then(|| state.lock.try_lock().unwrap());
            let _replacement = (case == "replaced").then(|| state.begin_baseline_retry());
            if case == "identity" {
                *state.lock.try_lock().unwrap() = std::sync::Weak::new();
            }
            let mut timer = Box::pin(api.wait_for_retry(chain, state, &attempt, wake, due));
            assert_waiting(timer.as_mut());
        }
    }

    #[tokio::test]
    async fn suspended_retry_rechecks_parent_revocation_expiry_and_attempt() {
        let chain = "solana:localnet";
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls.truncate(1);
        let api = Api::new(config).unwrap();
        let state = api.child_sync(chain).unwrap();
        let bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json")
        ).unwrap();
        let parent = bank.reference.clone();
        api.replica.install_baseline(bank).unwrap();
        api.replica.suspend(chain);
        let until = Instant::now() + Duration::from_secs(3);
        let wake = tokio::time::Instant::now() + Duration::from_secs(30);
        for case in ["wrong", "chain", "expired", "barrier", "revoked", "replaced"] {
            let attempt = state.begin_baseline_retry();
            let mut reference = parent.clone();
            if case == "wrong" {
                reference.journal_seq += 1;
            } else if case == "chain" {
                reference.block.chain_key = "solana:other".into();
            }
            let expires = if case == "expired" { Instant::now() } else { until };
            let _hint = attempt.hints.hint_child(&reference, expires);
            state.applying_barrier.store(case == "barrier", Ordering::Release);
            let floor = if case == "revoked" { parent.journal_seq } else { 0 };
            state.observed_revocation_seq.store(floor, Ordering::Release);
            let _replacement = (case == "replaced").then(|| state.begin_baseline_retry());
            let mut timer = Box::pin(api.wait_for_retry(chain, state, &attempt, wake, wake));
            assert_waiting(timer.as_mut());
        }
    }

    #[tokio::test]
    async fn initial_view_wait_is_shared_without_pinning_a_slot() {
        let api = single_view_api();
        api.replica.install_baseline(snapshot(1)).unwrap();
        api.replica.suspend(CHAIN);
        let deadline = Instant::now() + Duration::from_secs(2);
        let retry = api.chain_sync[CHAIN].begin_baseline_retry();
        let a = api.initial_quote_view(CHAIN, deadline);
        let b = api.initial_quote_view(CHAIN, deadline);
        tokio::pin!(a, b);
        assert_waiting(a.as_mut());
        assert_waiting(b.as_mut());
        assert_eq!(retry.published.receiver_count(), 2);
        api.replica.install_baseline(snapshot(2)).unwrap();
        let restored = api.replica.view(CHAIN).unwrap();
        retry.published.send_replace(Arc::downgrade(&restored));
        drop(retry);
        assert!(Arc::ptr_eq(&a.await.unwrap(), &restored));
        assert!(Arc::ptr_eq(&b.await.unwrap(), &restored));
        assert_eq!(api.replica.quote_view_stats(CHAIN).unwrap().chain_rejected, 0);
    }

    #[tokio::test]
    async fn initial_view_wait_rejects_later_attempts_and_superseded_publications() {
        let api = single_view_api();
        api.replica.install_baseline(snapshot(1)).unwrap();
        api.replica.suspend(CHAIN);
        let deadline = Instant::now() + Duration::from_secs(2);
        let failed = api.chain_sync[CHAIN].begin_baseline_retry();
        let first = api.initial_quote_view(CHAIN, deadline);
        tokio::pin!(first);
        assert_waiting(first.as_mut());
        drop(failed);
        let next = api.chain_sync[CHAIN].begin_baseline_retry();
        let second = api.initial_quote_view(CHAIN, deadline);
        tokio::pin!(second);
        assert_waiting(second.as_mut());
        api.replica.install_baseline(snapshot(2)).unwrap();
        next.published.send_replace(Arc::downgrade(&api.replica.view(CHAIN).unwrap()));
        assert_eq!(first.await.err().unwrap().0, "CHAIN_NOT_READY");
        api.replica.install_baseline(snapshot(3)).unwrap();
        assert_eq!(second.await.err().unwrap().0, "CHAIN_NOT_READY");
    }

    #[tokio::test]
    async fn initial_view_wait_respects_budget_and_drops_cancelled_subscribers() {
        let api = single_view_api();
        api.replica.install_baseline(snapshot(1)).unwrap();
        api.replica.suspend(CHAIN);
        let retry = api.chain_sync[CHAIN].begin_baseline_retry();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut wait = Box::pin(api.initial_quote_view(CHAIN, deadline));
        assert_waiting(wait.as_mut());
        drop(wait);
        assert_eq!(retry.published.receiver_count(), 0);
        assert_eq!(api.initial_quote_view(CHAIN, Instant::now()).await.err().unwrap().0, "CHAIN_NOT_READY");
        let short = Instant::now() + Duration::from_millis(20);
        assert_eq!(api.initial_quote_view(CHAIN, short).await.err().unwrap().0, "CHAIN_NOT_READY");
        assert_eq!(retry.published.receiver_count(), 0);
    }

    #[tokio::test]
    async fn waiting_for_fresh_state_releases_the_only_view_slot() {
        let api = single_view_api();
        api.replica.install_baseline(snapshot(1)).unwrap();
        let next = snapshot(2);
        let mut attempts = 0;
        let result = api
            .quote_with_current_view(CHAIN, Admission::Admin, None, |view, _, _| {
                attempts += 1;
                std::future::ready(if attempts == 1 {
                    api.replica.install_baseline(next.clone()).unwrap();
                    Err(err("STATE_TOO_OLD"))
                } else {
                    Ok(json!(view.reference))
                })
            })
            .await
            .unwrap();
        assert_eq!(result, json!(next.reference));
        assert_eq!(attempts, 2);
        assert_eq!(api.replica.quote_view_stats(CHAIN).unwrap().chain_rejected, 0);
    }

    #[tokio::test]
    async fn stale_wait_polls_again_within_a_shorter_than_journal_budget() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.api.quote_timeout_ms = 80;
        config.config.journal.poll_interval_ms = 200;
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(snapshot(1)).unwrap();
        let next = snapshot(2);
        let quote = api.quote_with_current_view(CHAIN, Admission::Admin, None, |view, _, _| {
            std::future::ready(if view.reference.journal_seq == 1 {
                Err(err("STATE_TOO_OLD"))
            } else {
                Ok(json!(view.reference))
            })
        });
        tokio::pin!(quote);
        // Publish only once the stale reader has entered its first sleep.
        tokio::select! {
            biased;
            result = &mut quote => panic!("expected pending quote: {result:?}"),
            _ = std::future::ready(()) => api.replica.install_baseline(next.clone()).unwrap(),
        }
        assert_eq!(quote.await.unwrap(), json!(next.reference));
        assert_eq!(api.metrics.refresh_retries.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn stale_wait_rejects_discontinuous_checkpoints_and_revocation() {
        for change in ["canonical", "writer", "barrier", "floor", "revoked"] {
            let api = single_view_api();
            api.replica.install_baseline(snapshot(1)).unwrap();
            let mut next = snapshot(2);
            let sync = &api.chain_sync[CHAIN];
            let mut attempts = 0;
            let result = api
                .quote_with_current_view(CHAIN, Admission::Admin, None, |_, _, _| {
                    attempts += 1;
                    assert_eq!(attempts, 1, "{change}");
                    match change {
                        "canonical" | "writer" => {
                            if change == "canonical" {
                                next.reference.canonical_epoch += 1;
                            } else {
                                next.reference.writer_epoch += 1;
                            }
                            api.replica.install_baseline(next.clone()).unwrap();
                        }
                        "barrier" => sync.applying_barrier.store(true, Ordering::Release),
                        "floor" => sync.observed_revocation_seq.store(1, Ordering::Release),
                        "revoked" => api.replica.suspend(CHAIN),
                        _ => unreachable!(),
                    }
                    std::future::ready(Err(err("STATE_TOO_OLD")))
                })
                .await;
            let expected = match change {
                "canonical" | "writer" => "SNAPSHOT_REORGED",
                _ => "CHAIN_NOT_READY",
            };
            assert_eq!(result.unwrap_err().0, expected, "{change}");
            assert_eq!(api.metrics.refresh_retries.load(Ordering::Relaxed), 0);
        }
    }

    #[tokio::test]
    async fn stale_wait_retains_original_error_until_the_deadline() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.api.quote_timeout_ms = 40;
        config.config.routing.max_state_age_ms = 60_000;
        let api = Api::new(config).unwrap();
        let mut old = snapshot(1);
        old.reference.block.timestamp_ms -= 120_000;
        api.replica.install_baseline(old).unwrap();
        let mut cutoff = None;
        let result = api
            .quote_with_current_view(CHAIN, Admission::Admin, None, |view, deadline, _| {
                assert!(cutoff.replace(deadline).is_none());
                std::future::ready(api.check_view(&view).map(|_| json!(view.reference)))
            })
            .await;
        assert_eq!(result.unwrap_err().0, "STATE_TOO_OLD");
        assert!(Instant::now() >= cutoff.unwrap());
    }

    #[tokio::test]
    async fn current_quote_retries_a_forward_refresh_with_the_original_deadline() {
        for kind in ["EXACT_IN", "EXACT_OUT"] {
            let api = single_view_api();
            let mut initial = snapshot(1);
            let pool = &mut initial.pools[0];
            pool.protocol = "pancake-v2".into();
            pool.adapter_version = "pancake-v2/core-1".into();
            pool.fee_numerator = 25;
            pool.fee_denominator = 10_000;
            pool.v2 = Some(xone_domain::protocols::V2State {
                swap: None,
                factory: format!("0x{:040x}", 4),
                code_sha256: "ab".repeat(32),
            });
            initial.reference.adapter_set_hash =
                xone_domain::hash(&[&pool.adapter_version]).unwrap();
            let mut current = snapshot(2);
            current.reference.adapter_set_hash = initial.reference.adapter_set_hash.clone();
            current.pools = initial.pools.clone();
            current.pools[0].reserve1 = "4000000".parse().unwrap();
            api.replica.install_baseline(initial.clone()).unwrap();
            let mut request = json!({"chainKey":CHAIN,"kind":kind,"sellToken":initial.pools[0].token0,
                "buyToken":initial.pools[0].token1,"slippageBps":50,"verification":"FAST"});
            let mut attempts = Vec::new();
            let result = api
                .quote_with_current_view(CHAIN, Admission::Admin, None, |view, deadline, scope| {
                    if attempts.is_empty() {
                        api.replica.install_baseline(current.clone()).unwrap();
                    }
                    attempts.push((view.reference.clone(), deadline));
                    let request = if kind == "EXACT_IN" {
                        request["sellAmount"] = json!("1000");
                        serde_json::from_value::<QuoteRequest>(request.clone())
                            .unwrap()
                            .into()
                    } else {
                        request["buyAmount"] = json!("1000");
                        request["maxSellAmount"] = json!("10000");
                        serde_json::from_value::<exact_out::ExactOutRequest>(request.clone())
                            .unwrap()
                            .into()
                    };
                    api.estimate(request, view, deadline, scope)
                })
                .await
                .unwrap();
            assert_eq!(result["snapshotRef"], json!(current.reference));
            assert_eq!(result["kind"], kind);
            assert_eq!(result["estimateOnly"], true);
            if kind == "EXACT_IN" {
                assert_eq!(result["grossBuyAmount"], "3986");
            } else {
                assert_eq!(result["requiredSellAmount"], "251");
            }
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[0], (initial.reference, attempts[1].1));
            assert_eq!(attempts[1].0, current.reference);
            assert_eq!(api.metrics.refresh_retries.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn current_quote_rejects_reorgs_owner_changes_and_incompatible_refreshes() {
        for changed in [
            "canonical",
            "writer",
            "same-height",
            "adjacent-parent",
            "scope",
            "revoked",
        ] {
            let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
            let api = Api::new(config).unwrap();
            let initial = snapshot(1);
            let mut next = snapshot(2);
            match changed {
                "canonical" => next.reference.canonical_epoch += 1,
                "writer" => next.reference.writer_epoch += 1,
                "same-height" => {
                    next.reference.block.number_or_slot = initial.reference.block.number_or_slot
                }
                "adjacent-parent" => {
                    next.reference.block.number_or_slot =
                        initial.reference.block.number_or_slot + 1;
                    next.reference.block.parent_hash = format!("0x{:064x}", 99);
                }
                "scope" => {
                    next.pools[0].pool_id = format!("0x{:040x}", 99);
                    next.reference.scope_hash = xone_domain::scope_hash(&next.pools).unwrap();
                }
                "revoked" => {}
                _ => unreachable!(),
            }
            api.replica.install_baseline(initial).unwrap();
            let mut attempts = 0;
            let result = api
                .quote_with_current_view(CHAIN, Admission::Admin, None, |view, _, _| {
                    attempts += 1;
                    if attempts == 1 {
                        if changed == "revoked" {
                            api.replica.suspend(CHAIN);
                        } else {
                            api.replica.install_baseline(next.clone()).unwrap();
                        }
                    }
                    std::future::ready(api.check_view(&view).map(|_| json!(view.reference)))
                })
                .await;
            assert_eq!(result.unwrap_err().0, "SNAPSHOT_REORGED", "{changed}");
            assert_eq!(attempts, 1, "{changed}");
        }
    }

    #[tokio::test]
    async fn current_quote_stops_after_one_forward_refresh_retry() {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(snapshot(1)).unwrap();
        let mut attempts = 0;
        let result = api
            .quote_with_current_view(CHAIN, Admission::Admin, None, |view, _, _| {
                attempts += 1;
                api.replica
                    .install_baseline(snapshot(attempts + 1))
                    .unwrap();
                std::future::ready(api.check_view(&view).map(|_| json!(view.reference)))
            })
            .await;
        assert_eq!(result.unwrap_err().0, "SNAPSHOT_REORGED");
        assert_eq!(attempts, 2);
    }
}
