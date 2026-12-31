//! Offline verifier for ordered FAST projections, independent of the API's
//! commitment builder. Version 1 envelopes exist with two wire formats.
use serde_json::{json, Value};
use std::collections::BTreeMap;
use xone_domain::{hash, Amount, Snapshot};
use xone_execution_plan::{
    exact_out::{ExactOutPlan, ENGINE},
    Context, Plan,
};
use xone_quote_api::{ExactOutRequest, QuoteRequest};
use xone_routing::Funds;

type Error = Box<dyn std::error::Error>;
type Check<T> = Result<T, Error>;

pub fn project_error(prefix: &str, err: Error) -> Error {
    let suffix = match (prefix, err.to_string().as_str()) {
        ("EXACT_OUT", "EXPIRY") => "EXPIRY",
        ("EXACT_OUT", "REQUEST_HASH" | "QUOTE_ID") => "COMMITMENT",
        (_, "EXPIRY") => "EXPIRY_REQUIRED",
        (_, "REQUEST_HASH") => "REQUEST_HASH",
        (_, "QUOTE_ID") => "QUOTE_HASH",
        _ => return err,
    };
    format!("{prefix}_PROJECT_{suffix}").into()
}

// Any surviving current-format marker requires the complete commitment.
// Old ExactOut quotes already carried candidateSearch, but no strategy.
fn current(q: &Value) -> bool {
    [
        "searchPolicyLimits",
        "searchPolicyHash",
        "executionBinding",
        "executionBindingHash",
        "routeSettlements",
        "routeSettlementHash",
    ]
    .iter()
    .any(|k| q.get(*k).is_some())
        || q["quality"]["candidateSearch"].get("strategy").is_some()
        || q["quality"].get("optionalEvidenceDeadlineHit").is_some()
}

#[allow(dead_code)] // Each standalone example uses one direction.
pub fn exact_in(snapshot: &Snapshot, req: &QuoteRequest, p: &Plan, q: &Value) -> Check<String> {
    let mut settlements = Vec::new();
    if current(q) {
        // ExactIn traces are intentionally skipped by Plan serialization.
        let replay = xone_optimizer::evaluate_allocation_with_funds(
            &snapshot.pools,
            &p.allocation.routes,
            &Amount::zero(),
            Funds {
                sender: &req.caller,
                recipient: &req.recipient,
            },
        )?;
        if json!(replay) != json!(p.allocation)
            || replay.sell_amount != req.sell_amount
            || q["sellAmount"] != json!(req.sell_amount)
            || q["consumedIn"] != json!(replay.sell_amount)
            || q["grossBuyAmount"] != json!(replay.gross_buy_amount)
            || q.get("maxSellAmount").is_some()
            || (!replay.route_amounts.is_empty()
                && replay.route_amounts.len() != replay.routes.len())
        {
            return Err("PROJECT_ALLOCATION".into());
        }
        for (i, trace) in replay.route_amounts.iter().enumerate() {
            let tokens = &replay.routes[i].path.tokens;
            let mut entry = json!({"routeIndex":i,"tokens":tokens,"amounts":trace.amounts,
                "amountUnits":trace.amount_units});
            let mut transfers = Vec::new();
            for (&hop, fee) in &trace.intermediate_transfer_fees {
                let gross = trace.amounts.get(hop + 1).ok_or("PROJECT_TRANSFER")?;
                if fee >= gross {
                    return Err("PROJECT_TRANSFER".into());
                }
                transfers.push(json!({"hopIndex":hop,"token":tokens.get(hop+1).ok_or("PROJECT_TRANSFER")?,
                    "amountDebited":gross,"transferFee":fee,"amountDelivered":Amount::checked(&gross.0 - &fee.0)?}));
            }
            if !transfers.is_empty() {
                entry["intermediateTransfers"] = json!(transfers);
            }
            settlements.push(entry);
        }
    }
    verify(snapshot, &json!(req), &p.context, &json!(p), q, settlements)
}

#[allow(dead_code)]
pub fn exact_out(
    snapshot: &Snapshot,
    req: &ExactOutRequest,
    p: &ExactOutPlan,
    q: &Value,
) -> Check<String> {
    let mut settlements = Vec::new();
    if current(q) {
        let a = &p.allocation;
        if a.gross_output() < &a.target_output
            || a.target_output != req.buy_amount
            || a.input_budget != req.max_sell_amount
            || q["consumedIn"] != json!(a.required_input)
            || q["requiredSellAmount"] != json!(a.required_input)
            || q["grossBuyAmount"] != json!(a.gross_output())
            || q["outputSurplus"]
                != json!(Amount::checked(&a.gross_output().0 - &a.target_output.0)?)
            || q["intermediateSurplus"] != json!(a.intermediate_surplus()?)
        {
            return Err("PROJECT_ALLOCATION".into());
        }
        for (i, r) in a.routes.iter().enumerate() {
            if r.amounts.len() != r.edges.len() + 1
                || r.tokens.len() != r.amounts.len()
                || (!r.amount_units.is_empty() && r.amount_units.len() != r.amounts.len())
                || r.output_target() > &r.amount_out
            {
                return Err("PROJECT_SETTLEMENT".into());
            }
            r.validate_intermediate_transfer_fees()?;
            let unit = |n: usize| r.amount_units.get(n).map_or("token-atom", String::as_str);
            let zero = Amount::zero();
            let mut hops = Vec::new();
            for (j, e) in r.edges.iter().enumerate() {
                let next = j + 1;
                let onward = &r.amounts[next];
                let token = &r.tokens[next];
                let surplus = if next < r.edges.len() {
                    r.intermediate_surplus.get(token).unwrap_or(&zero)
                } else {
                    &zero
                };
                let fee = r.intermediate_transfer_fees.get(&j);
                let delivered = match fee {
                    Some(f) if f <= onward => Amount::checked(&onward.0 - &f.0)?,
                    Some(_) => return Err("PROJECT_TRANSFER".into()),
                    None => Amount::checked(&onward.0 + &surplus.0)?,
                };
                let mut hop = json!({"poolId":e.pool_id,"tokenIn":r.tokens[j],"tokenOut":token,
                    "amountIn":r.amounts[j],"amountDelivered":delivered,"inputUnit":unit(j),"outputUnit":unit(next)});
                if next < r.edges.len() {
                    hop["intermediateSurplus"] = json!(surplus);
                    hop["nextHopInput"] = json!(if fee.is_some() { &delivered } else { onward });
                }
                if let Some(f) = fee {
                    hop["amountDebited"] = json!(onward);
                    hop["intermediateTransferFee"] = json!(f);
                }
                if let Some(f) = j
                    .checked_sub(1)
                    .and_then(|k| r.intermediate_transfer_fees.get(&k))
                {
                    if f > &r.amounts[j] {
                        return Err("PROJECT_TRANSFER".into());
                    }
                    hop["amountInAfterTransferFee"] =
                        json!(Amount::checked(&r.amounts[j].0 - &f.0)?);
                }
                hops.push(hop);
            }
            settlements.push(
                json!({"routeIndex":i,"hops":hops,"targetOutput":r.output_target(),
                "outputSurplus":Amount::checked(&r.amount_out.0 - &r.output_target().0)?}),
            );
        }
    }
    verify(snapshot, &json!(req), &p.context, &json!(p), q, settlements)
}

fn shared_reserve_seeds_match(limits: &Value, version: u32) -> bool {
    let triple = json!({
        "policy":"UNISWAP_V2_COMPLETE_AGGREGATE_PRIOR_FLOW_BEST_PER_ORDER",
        "maxOrderAtoms":128,"maxHops":3,"maxEstimates":48006,"maxProposals":6,
        "minRemainingEvaluations":6,"exactIn":true,"exactOut":true,
    });
    let pair = json!({
        "policy":"UNISWAP_V2_COMPLETE_ORDERED_PAIR_BEST_PER_ORDER",
        "maxOrderAtoms":128,"maxHops":3,"maxEstimates":762,"maxProposals":6,
        "minRemainingEvaluations":12,"exactIn":true,"exactOut":true,
    });
    let mut branch = json!({
        "maxAtoms":128,"maxBranchHops":2,"maxEstimates":8001,"maxProposals":1,
    });
    if version >= 218 {
        branch["maxExactOutAtoms"] = 512.into();
        branch["maxExactOutEstimates"] = 130305.into();
    }
    limits.get("sharedTripleReserveSeeds") == (version >= 215).then_some(&triple)
        && limits.get("sharedPairReserveSeeds") == (version >= 216).then_some(&pair)
        && limits.get("sharedV2BranchTripleSeed") == (version >= 217).then_some(&branch)
}

#[test]
fn shared_reserve_seeds_are_complete_and_version_bound() {
    let mut limits = json!({});
    assert!(shared_reserve_seeds_match(&limits, 214));
    assert!(!shared_reserve_seeds_match(&limits, 215));
    limits["sharedTripleReserveSeeds"] = json!({
        "policy":"UNISWAP_V2_COMPLETE_AGGREGATE_PRIOR_FLOW_BEST_PER_ORDER",
        "maxOrderAtoms":128,"maxHops":3,"maxEstimates":48006,"maxProposals":6,
        "minRemainingEvaluations":6,"exactIn":true,"exactOut":true,
    });
    assert!(shared_reserve_seeds_match(&limits, 215));
    assert!(!shared_reserve_seeds_match(&limits, 214));
    assert!(!shared_reserve_seeds_match(&limits, 216));
    let mut old = limits.clone();
    old["sharedTripleReserveSeeds"]["maxEstimates"] = 48007.into();
    assert!(!shared_reserve_seeds_match(&old, 215));
    limits["sharedPairReserveSeeds"] = json!({
        "policy":"UNISWAP_V2_COMPLETE_ORDERED_PAIR_BEST_PER_ORDER",
        "maxOrderAtoms":128,"maxHops":3,"maxEstimates":762,"maxProposals":6,
        "minRemainingEvaluations":12,"exactIn":true,"exactOut":true,
    });
    assert!(shared_reserve_seeds_match(&limits, 216));
    assert!(!shared_reserve_seeds_match(&limits, 215));
    assert!(!shared_reserve_seeds_match(&limits, 217));
    let mut old = limits.clone();
    old["sharedPairReserveSeeds"]["minRemainingEvaluations"] = 6.into();
    assert!(!shared_reserve_seeds_match(&old, 216));
    limits["sharedV2BranchTripleSeed"] = json!({
        "maxAtoms":128,"maxBranchHops":2,"maxEstimates":8001,"maxProposals":1,
    });
    assert!(shared_reserve_seeds_match(&limits, 217));
    assert!(!shared_reserve_seeds_match(&limits, 216));
    assert!(!shared_reserve_seeds_match(&limits, 218));
    let mut extended = limits.clone();
    extended["sharedV2BranchTripleSeed"]["maxExactOutAtoms"] = 512.into();
    extended["sharedV2BranchTripleSeed"]["maxExactOutEstimates"] = 130305.into();
    assert!(shared_reserve_seeds_match(&extended, 218));
    assert!(!shared_reserve_seeds_match(&extended, 217));
    for (version, policy) in [(217, limits), (218, extended)] {
        for name in ["sharedTripleReserveSeeds", "sharedPairReserveSeeds", "sharedV2BranchTripleSeed"] {
            for key in policy[name].as_object().unwrap().keys() {
                let mut changed = policy.clone();
                changed[name].as_object_mut().unwrap().remove(key);
                assert!(!shared_reserve_seeds_match(&changed, version));
                changed[name][key.as_str()] = 0.into();
                assert!(!shared_reserve_seeds_match(&changed, version));
            }
        }
    }
}

fn shared_neighborhood_matches(limits: &Value, enabled: bool) -> bool {
    let neighborhood = json!({
        "policy":"NEAREST_THIRD_FIRST_TWO_ALL_ORDERS_AFTER_COMPLETE_GRID",
        "maxOrderAtoms":128,"maxIntegerPlans":4096,"radiusAtoms":3,
        "maxProposals":294,"exactIn":true,"exactOut":true,
    });
    limits.get("sharedTripleNeighborhood") == enabled.then_some(&neighborhood)
}

#[test]
fn shared_neighborhood_is_complete_and_version_bound() {
    let mut limits = json!({});
    assert!(shared_neighborhood_matches(&limits, false));
    assert!(!shared_neighborhood_matches(&limits, true));
    limits["sharedTripleNeighborhood"] = json!({
        "policy":"NEAREST_THIRD_FIRST_TWO_ALL_ORDERS_AFTER_COMPLETE_GRID",
        "maxOrderAtoms":128,"maxIntegerPlans":4096,"radiusAtoms":3,
        "maxProposals":294,"exactIn":true,"exactOut":true,
    });
    assert!(shared_neighborhood_matches(&limits, true));
    assert!(!shared_neighborhood_matches(&limits, false));
    for key in limits["sharedTripleNeighborhood"].as_object().unwrap().keys() {
        let mut changed = limits.clone();
        let fields = changed["sharedTripleNeighborhood"].as_object_mut().unwrap();
        fields.remove(key);
        assert!(!shared_neighborhood_matches(&changed, true));
    }
    limits["sharedTripleNeighborhood"]["exactOut"] = false.into();
    assert!(!shared_neighborhood_matches(&limits, true));
}

fn fee_seed_order_matches(limits: &Value, version: u32) -> bool {
    let order = limits.get("singleRouteCostSeedOrder");
    if version < 197 {
        return order.is_none();
    }
    match order.and_then(Value::as_str) {
        Some("BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER") => true,
        Some("ALL_FULL_PATHS_PRICED_NET_LEADER_FIRST_ELSE_GROSS_THEN_FUNDABLE_DIRECT") => {
            (219..=223).contains(&version)
                && matches!(
                    (limits["maxSplits"].as_u64(), limits["evmCandidateCostMaxPlans"].as_u64()),
                    (Some(1), Some(4..=16)) | (Some(2), Some(5..=16))
                )
        }
        _ => false,
    }
}

#[test]
fn net_seed_requires_room_to_probe_two_paths() {
    let mut limits = json!({
        "singleRouteCostSeedOrder":"ALL_FULL_PATHS_PRICED_NET_LEADER_FIRST_ELSE_GROSS_THEN_FUNDABLE_DIRECT"
    });
    assert!(!fee_seed_order_matches(&limits, 219));
    for (splits, minimum) in [(1, 4), (2, 5)] {
        limits["maxSplits"] = splits.into();
        limits["evmCandidateCostMaxPlans"] = minimum.into();
        assert!(fee_seed_order_matches(&limits, 219));
        assert!(fee_seed_order_matches(&limits, 222));
        assert!(fee_seed_order_matches(&limits, 223));
        assert!(!fee_seed_order_matches(&limits, 218));
        limits["evmCandidateCostMaxPlans"] = (minimum - 1).into();
        assert!(!fee_seed_order_matches(&limits, 219));
        assert!(!fee_seed_order_matches(&limits, 222));
        assert!(!fee_seed_order_matches(&limits, 223));
    }
    limits["singleRouteCostSeedOrder"] =
        "BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER".into();
    assert!(fee_seed_order_matches(&limits, 219));
}

fn request_budget_matches(q: &Value, version: u32) -> bool {
    let limits = &q["searchPolicyLimits"];
    for (key, value) in [
        ("multiAssetPoolSlotPolicy", "ONE_SLOT_PER_PHYSICAL_POOL_PER_PREFIX"),
        (
            "candidateSimulationBudgetScope",
            "REQUEST_ACROSS_REFRESH_ORDINARY_AND_SHARED_OP_TEMPLATES_SEPARATE",
        ),
    ] {
        if limits.get(key) != (version >= 219).then_some(&json!(value)) {
            return false;
        }
    }
    let ranking = &q["quality"]["costRanking"];
    if version < 219 {
        return ranking.get("requestAttempts").is_none();
    }
    if ["requestAttempts", "simulationAttempts", "sharedSimulationAttempts", "preSignatureFeeReserves"]
        .iter()
        .all(|key| ranking.get(*key).is_none())
    {
        return true;
    }
    let cap_key = if q["chainKey"].as_str().is_some_and(|key| key.starts_with("solana:")) {
        "solanaCandidateCostMaxPlans"
    } else {
        "evmCandidateCostMaxPlans"
    };
    let count = |key: &str| ranking.get(key).map_or(Some(0), Value::as_u64);
    let current = count("simulationAttempts")
        .and_then(|ordinary| ordinary.checked_add(count("sharedSimulationAttempts")?));
    let current_op = ranking
        .get("preSignatureFeeReserves")
        .map_or(Some(0), |r| r["attemptedPlans"].as_u64());
    let (Some(cap), Some(current), Some(current_op)) = (limits[cap_key].as_u64(), current, current_op) else {
        return false;
    };
    if current > cap || current_op > cap {
        return false;
    }
    let Some(attempts) = ranking.get("requestAttempts") else {
        return true;
    };
    if !attempts.as_object().is_some_and(|fields| fields.len() == 5) {
        return false;
    }
    let (Some(reused), Some(previous), Some(previous_op)) = (
        attempts["reused"].as_bool(),
        attempts["previousSimulationPlans"].as_u64(),
        attempts["previousOpTemplates"].as_u64(),
    ) else {
        return false;
    };
    let matches = |key: &str, prior: u64, view: u64| {
        attempts[key].as_u64().is_some_and(|total| {
            total <= cap && total.checked_sub(prior) == Some(if reused { 0 } else { view })
        })
    };
    (previous > 0 || previous_op > 0)
        && matches("simulationPlans", previous, current)
        && matches("opTemplates", previous_op, current_op)
}

#[test]
fn request_budget_is_version_bound_and_counts_only_fresh_attempts() {
    let mut q = json!({"chainKey":"evm:1","searchPolicyLimits":{"evmCandidateCostMaxPlans":3},
        "quality":{"costRanking":{"simulationAttempts":1,"sharedSimulationAttempts":1,
            "preSignatureFeeReserves":{"attemptedPlans":2}}}});
    assert!(request_budget_matches(&q, 218));
    assert!(!request_budget_matches(&q, 219));
    q["searchPolicyLimits"]["multiAssetPoolSlotPolicy"] = "ONE_SLOT_PER_PHYSICAL_POOL_PER_PREFIX".into();
    q["searchPolicyLimits"]["candidateSimulationBudgetScope"] =
        "REQUEST_ACROSS_REFRESH_ORDINARY_AND_SHARED_OP_TEMPLATES_SEPARATE".into();
    assert!(request_budget_matches(&q, 219));
    assert!(!request_budget_matches(&q, 218));
    q["quality"]["costRanking"]["sharedSimulationAttempts"] = 3.into();
    assert!(!request_budget_matches(&q, 219));
    q["quality"]["costRanking"]["sharedSimulationAttempts"] = 1.into();
    q["quality"]["costRanking"]["preSignatureFeeReserves"]["attemptedPlans"] = 4.into();
    assert!(!request_budget_matches(&q, 219));
    q["quality"]["costRanking"]["preSignatureFeeReserves"]["attemptedPlans"] = 2.into();
    q["quality"]["costRanking"]["requestAttempts"] = json!({
        "previousSimulationPlans":1,"simulationPlans":3,"previousOpTemplates":1,"opTemplates":3,"reused":false
    });
    assert!(request_budget_matches(&q, 219));
    q["quality"]["costRanking"]["requestAttempts"]["reused"] = true.into();
    assert!(!request_budget_matches(&q, 219));
    q["quality"]["costRanking"]["requestAttempts"]["simulationPlans"] = 1.into();
    q["quality"]["costRanking"]["requestAttempts"]["opTemplates"] = 1.into();
    assert!(request_budget_matches(&q, 219));
    q["quality"]["costRanking"]["simulationAttempts"] = u64::MAX.into();
    assert!(!request_budget_matches(&q, 219));
}

fn bounded_search_matches(q: &Value, bounded: bool) -> bool {
    let limits = &q["searchPolicyLimits"];
    for (key, value) in [
        ("maxFeeProbePaths", 32),
        ("feeProbePlanDivisor", 2),
        ("feeProbeTimeDivisor", 4),
        ("maxIndependentGridParts", 32),
        ("minIndependentGridEvaluations", 3),
    ] {
        if limits.get(key) != bounded.then_some(&json!(value)) {
            return false;
        }
    }
    let quality = &q["quality"];
    let probe = &quality["candidateSearch"]["executionFeePruning"];
    let hit = probe["pathLimitHit"] == true || probe["reason"] == "PROBE_PATH_LIMIT";
    let reasons = quality["budgetReasons"].as_array();
    let reported =
        reasons.is_some_and(|rows| rows.iter().any(|code| code == "FEE_PROBE_PATH_LIMIT"));
    if hit != reported {
        return false;
    }
    if !bounded {
        return !hit && probe.get("pathsLowerBound").is_none();
    }
    if !reasons.is_some_and(|rows| quality["budgetExhausted"] == !rows.is_empty()) {
        return false;
    }
    match probe["paths"].as_u64() {
        Some(0..=32) => !hit && probe["pathsLowerBound"] == false,
        Some(33) => {
            probe["pathsLowerBound"] == true
                && probe["simulationAttempts"].as_u64().is_some_and(|attempts| attempts <= 32)
                && (hit || probe["reason"] == "NO_COMPARABLE_EXECUTION_MODEL")
        }
        _ => false,
    }
}

fn verify(
    snapshot: &Snapshot,
    req: &Value,
    ctx: &Context,
    plan: &Value,
    q: &Value,
    settlements: Vec<Value>,
) -> Check<String> {
    if req["verification"] != "FAST"
        || q["verification"]["level"] != "INDICATIVE"
        || q["verification"]["success"] != false
        || q.get("executionSelectionHash").is_some()
        || q["quality"]["costRanking"]
            .get("executionSelection")
            .is_some()
        || q["quality"]["orderedExecutionAvailable"] == false
        || q["quality"].get("sharedBasis").is_some()
        || q["quality"].get("orderedExecution").is_some()
    {
        return Err("PROJECT_ORDERED_FAST_REQUIRED".into());
    }
    let out = req["kind"] == "EXACT_OUT";
    let net = if out {
        "netSellAmountEstimate"
    } else {
        "netBuyAmountEstimate"
    };
    if q.get(net) != Some(&Value::Null) {
        return Err("PROJECT_VERIFICATION_BOUNDARY".into());
    }
    let ranking = &q["quality"]["costRanking"];
    // These projection envelopes cannot independently verify a prepared
    // Solana message and its same-Bank fee evidence.
    if (ranking["version"] == "xone-solana-candidate-execution-costs/1"
        && !ranking["selectedExecution"].is_null())
        || q["costs"]["scope"] == "SELECTED_SOLANA_PREPARED_MESSAGE"
    {
        return Err("PROJECT_SOLANA_FEE_BINDING_UNSUPPORTED".into());
    }
    let engine = if out { ENGINE } else { "xone-router/0.1" };
    let policy = &plan["economic_policy_hash"];
    if q["economicPolicyHash"] != *policy || q["engineVersion"] != engine {
        return Err("REQUEST_HASH".into());
    }
    let expires = q["validity"]["expiresAtMs"].as_u64().ok_or("EXPIRY")?;
    if expires != ctx.deadline_ms {
        return Err("QUOTE_ID".into());
    }
    let mut request =
        json!({"request":req,"view_id":q["quoteViewId"],"policy":policy,"engine":engine});
    let modern = current(q);
    let announced = &q["quality"]["candidateSearch"]["strategy"];
    if modern {
        let limits = &q["searchPolicyLimits"];
        let version = match limits["policyVersion"].as_str() {
            Some("quote-search-policy/192") => 192,
            Some("quote-search-policy/193") => 193,
            Some("quote-search-policy/194") => 194,
            Some("quote-search-policy/195") => 195,
            Some("quote-search-policy/196") => 196,
            Some("quote-search-policy/197") => 197,
            Some("quote-search-policy/198") => 198,
            Some("quote-search-policy/199") => 199,
            Some("quote-search-policy/200") => 200,
            Some("quote-search-policy/201") => 201,
            Some("quote-search-policy/202") => 202,
            Some("quote-search-policy/203") => 203,
            Some("quote-search-policy/204") => 204,
            Some("quote-search-policy/205") => 205,
            Some("quote-search-policy/206") => 206,
            Some("quote-search-policy/207") => 207,
            Some("quote-search-policy/208") => 208,
            Some("quote-search-policy/209") => 209,
            Some("quote-search-policy/210") => 210,
            Some("quote-search-policy/211") => 211,
            Some("quote-search-policy/212") => 212,
            Some("quote-search-policy/213") => 213,
            Some("quote-search-policy/214") => 214,
            Some("quote-search-policy/215") => 215,
            Some("quote-search-policy/216") => 216,
            Some("quote-search-policy/217") => 217,
            Some("quote-search-policy/218") => 218,
            Some("quote-search-policy/219") => 219,
            Some("quote-search-policy/220") => 220,
            Some("quote-search-policy/221") => 221,
            Some("quote-search-policy/222") => 222,
            Some("quote-search-policy/223") => 223,
            _ => return Err("PROJECT_SEARCH_POLICY".into()),
        };
        let (forward, reverse) = if version >= 223 {
            (xone_routing::EXACT_IN_SEARCH_STRATEGY, xone_routing::exact_out::SEARCH_STRATEGY)
        } else if version >= 219 {
            ("FORWARD_TOKEN_BEAM_V46", "REVERSE_TOKEN_BEAM_V71")
        } else if version >= 216 {
            ("FORWARD_TOKEN_BEAM_V45", "REVERSE_TOKEN_BEAM_V70")
        } else if version >= 212 {
            ("FORWARD_TOKEN_BEAM_V44", "REVERSE_TOKEN_BEAM_V69")
        } else if version == 211 {
            ("FORWARD_TOKEN_BEAM_V43", "REVERSE_TOKEN_BEAM_V68")
        } else if version >= 208 {
            ("FORWARD_TOKEN_BEAM_V42", "REVERSE_TOKEN_BEAM_V67")
        } else if version >= 203 {
            ("FORWARD_TOKEN_BEAM_V41", "REVERSE_TOKEN_BEAM_V66")
        } else if version == 202 {
            ("FORWARD_TOKEN_BEAM_V40", "REVERSE_TOKEN_BEAM_V65")
        } else if version == 201 {
            ("FORWARD_TOKEN_BEAM_V39", "REVERSE_TOKEN_BEAM_V64")
        } else if version >= 198 {
            ("FORWARD_TOKEN_BEAM_V38", "REVERSE_TOKEN_BEAM_V63")
        } else if version >= 196 {
            ("FORWARD_TOKEN_BEAM_V37", "REVERSE_TOKEN_BEAM_V62")
        } else {
            ("FORWARD_TOKEN_BEAM_V36", "REVERSE_TOKEN_BEAM_V61")
        };
        let strategy = if out { reverse } else { forward };
        let search = hash(
            &json!({"version":limits["policyVersion"],"economicPolicyHash":policy,
            "limits":limits,"exactInStrategy":forward,"exactOutStrategy":reverse}),
        )?;
        let direct = if version >= 212 {
            json!("FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_CONNECTED_AND_SHARED_V2")
        } else if version == 211 {
            json!("FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_AND_CONNECTED_INTERMEDIATE")
        } else if version >= 209 {
            json!("FULL_COST_WHEN_COMPARABLE_WITH_GROSS_AND_SPLIT_FALLBACK")
        } else if version >= 198 {
            json!("KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_BEST_FUNDABLE_FULL_DIRECT")
        } else {
            json!("KEEP_FULL_FALLBACK_AND_SPLIT_COVER_THEN_MISSING_FULL_DIRECT")
        };
        let branches = json!({"maxEvaluations":256,"largeBranchParts":32});
        let refinement_policy = if version >= 199 {
            "CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS"
        } else {
            "ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS"
        };
        let refinement = json!({"maxReplays":32,"policy":refinement_policy});
        let mut rounding = json!({
            "scope":"INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR",
            "policy":"ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY",
            "maxBoundariesPerPair":4,"maxProposalsPerPair":2,
        });
        if version >= 205 {
            rounding["centerPolicy"] = "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND".into();
            rounding["maxActiveCentersPerPair"] = 1.into();
        }
        let active_shared = json!({
            "scope":"SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3",
            "policy":"ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND",
            "maxPairs":4,"maxProposalsPerPair":4,
        });
        let active_routes = json!({
            "scope":"INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR",
            "policy":"ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND",
            "maxRoutes":32,"maxProposalsPerSubset":2,
        });
        let base_mixed_v3 = json!({
            "scope":"BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR",
            "policy":"ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY",
            "maxLegs":32,"maxPairs":32,"maxBoundariesPerPair":4,
            "maxProposalsPerPair":2,
        });
        let probes = if version >= 208 {
            xone_routing::CANDIDATE_PAIR_PROBE_POLICY
        } else if version >= 203 {
            "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_AND_TAILS"
        } else {
            "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_AND_GAPS"
        };
        let shared_cap = if version >= 207 { 8 } else { 4 };
        let triple = json!({
            "scope":"THREE_SPLIT_ELIGIBLE_PATHS_WITH_SHARED_STATE_ABOVE_INTEGER_PLAN_LIMIT",
            "policy":"NEAR_THIRDS_AND_TWO_QUARTERS_PLUS_ONE_ALL_ORDERS_AFTER_COMPLETE_GRID",
            "maxOrderAtoms":128,"maxIntegerPlans":4096,"maxProposals":36,
        });
        let supplement = json!({
            "maxLabelsPerTokenPerHop": xone_routing::MAX_SUPPLEMENT_LABELS,
            "maxBfsEdges": xone_routing::MAX_SUPPLEMENT_BFS_EDGES,
            "maxPrices": xone_routing::MAX_SUPPLEMENT_PRICES,
            "maxVerifications": xone_routing::MAX_SUPPLEMENT_VERIFICATIONS,
            "maxAddedCandidates": xone_routing::MAX_SUPPLEMENT_CANDIDATES,
            "remainingTimeDivisor": xone_routing::SUPPLEMENT_TIME_DIVISOR,
            "requestRemainingTimeDivisor": xone_routing::SUPPLEMENT_REQUEST_TIME_DIVISOR,
        });
        if *announced != strategy
            || limits.get("supplement") != (version >= 223).then_some(&supplement)
            || !bounded_search_matches(q, version >= 210)
            || limits.get("exactInSharedTripleRefinement") != (version >= 213).then_some(&triple)
            || (version >= 213 && limits["maxSharedIntegerPlans"] != triple["maxIntegerPlans"])
            || !shared_neighborhood_matches(limits, version >= 214)
            || !shared_reserve_seeds_match(limits, version)
            || !request_budget_matches(q, version)
            || limits.get("minIntermediateDegree") != (version >= 211).then_some(&json!(3))
            || limits["candidatePairProbePolicy"] != probes
            || limits.get("baseMixedV3Split") != (version >= 204).then_some(&base_mixed_v3)
            || limits.get("v3FeeRounding") != (version >= 200).then_some(&rounding)
            || limits.get("v3ActiveRouteSplit") != (version >= 206).then_some(&active_routes)
            || limits.get("v3ActiveSharedSplit") != (version >= 207).then_some(&active_shared)
            || (version >= 207 && limits["sharedCurveSeeds"]["maxPairs"] != 4)
            || ((version >= 207 || limits.get("sharedCurveSeeds").is_some())
                && limits["sharedCurveSeeds"]["maxProposalsPerPair"] != shared_cap)
            || !fee_seed_order_matches(limits, version)
            || limits.get("finalCandidateRetentionPolicy") != (version >= 196).then_some(&direct)
            || limits.get("sharedV2BranchSearch") != (version >= 194).then_some(&branches)
            || limits.get("sharedV2DagRefinement") != (version >= 193).then_some(&refinement)
            || limits["sharedV2DagIntegerSearch"] != json!({"maxOrderAtoms":32,"maxReplays":64})
            || q["searchPolicyHash"] != search
        {
            return Err("PROJECT_SEARCH_POLICY".into());
        }
        request["candidate_search"] = strategy.into();
        request["search_policy_hash"] = search.into();
        match (&ranking["priceBookHash"], &ranking["publicationRevision"]) {
            (Value::Null, Value::Null) => {}
            (Value::String(book), revision) if !book.is_empty() && revision.is_u64() => {
                request["candidate_price_book"] = json!([book, revision]);
            }
            _ => return Err("PROJECT_PRICE_IDENTITY".into()),
        }
    } else if !announced.is_null() {
        // The first token-beam archives predate searchPolicyHash.
        let legacy = if out {
            "REVERSE_TOKEN_BEAM_V1"
        } else {
            "FORWARD_TOKEN_BEAM_V1"
        };
        if *announced != legacy {
            return Err("REQUEST_HASH".into());
        }
        request["candidate_search"] = legacy.into();
    }
    let request_hash = hash(&request)?;
    if q["requestHash"] != request_hash {
        return Err("REQUEST_HASH".into());
    }
    let mut id =
        json!({"request_hash":request_hash,"plan_hash":plan["plan_hash"],"expires":expires});
    if modern {
        let reference = &snapshot.reference;
        if q["kind"] != req["kind"]
            || q["snapshotRef"] != json!(reference)
            || plan["snapshot"] != q["snapshotRef"]
            || q["chainKey"] != reference.block.chain_key
            || q["quoteViewId"] != hash(reference)?
            || q["ownerService"] != reference.owner_service
            || q["onlineGeneration"] != reference.online_generation
            || q["scopeHash"] != reference.scope_hash
            || q["validity"]["canonicalEpoch"] != reference.canonical_epoch
            || q["graphVersion"].as_u64().is_none_or(|v| v == 0)
        {
            return Err("PROJECT_QUOTE_VIEW".into());
        }
        if q["planHash"] != plan["plan_hash"]
            || q["routes"] != plan["allocation"]["routes"]
            || q["minBuyAmount"] != plan["min_buy_amount"]
            || q["maxSellAmount"] != plan["max_sell_amount"]
            || q["refund"] != "0"
            || !q["costs"].is_object()
        {
            return Err("PROJECT_ALLOCATION".into());
        }
        // A direct ExactIn normally has no amount trace. Decide from replay,
        // never from the presence of the two untrusted settlement fields.
        if settlements.is_empty() {
            if out || q.get("routeSettlements").is_some() || q.get("routeSettlementHash").is_some()
            {
                return Err("PROJECT_SETTLEMENT".into());
            }
        } else {
            let domain = if out {
                "exact-out-route-settlement/v1"
            } else {
                "exact-in-route-settlement/v1"
            };
            let digest = hash(&(domain, &plan["plan_hash"], &settlements))?;
            if q["routeSettlements"] != json!(settlements) || q["routeSettlementHash"] != digest {
                return Err("PROJECT_SETTLEMENT".into());
            }
            id["route_settlement_hash"] = digest.into();
        }
        id["execution_binding_hash"] = binding(snapshot, ctx, plan, q)?.into();
    }
    let prefix = if out { "xo-" } else { "" };
    if q["quoteId"] != format!("{prefix}{}", hash(&id)?) {
        return Err("QUOTE_ID".into());
    }
    Ok(request_hash)
}

// A stream can already be at graphVersion > 1. Rebuilding as a new replica
// would force version 1. Use the archived generation with the snapshot's
// complete protocol partitions, including non-selected and excluded pools.
fn binding(snapshot: &Snapshot, ctx: &Context, plan: &Value, q: &Value) -> Check<String> {
    let graph = xone_routing::Graph::build(&snapshot.pools)?;
    let routes = &plan["allocation"]["routes"];
    let mut views = BTreeMap::<String, String>::new();
    let mut steps = Vec::new();
    let mut protocols = Vec::new();
    let mut pools = Vec::new();
    for (i, route) in routes
        .as_array()
        .ok_or("PROJECT_ROUTES")?
        .iter()
        .enumerate()
    {
        let path = route.get("path").unwrap_or(route);
        for (j, edge) in path["edges"]
            .as_array()
            .ok_or("PROJECT_EDGES")?
            .iter()
            .enumerate()
        {
            let p = snapshot
                .pools
                .iter()
                .find(|p| {
                    edge["pool_id"] == p.pool_id
                        && edge["protocol"] == p.protocol
                        && p.chain_key == ctx.chain_key
                        && !p.adapter_version.is_empty()
                        && graph.has_pool_edges(&p.pool_id)
                })
                .ok_or("PROJECT_POOL")?;
            let key = format!("{}@{}", p.protocol, p.adapter_version);
            if !views.contains_key(&key) {
                let mut group: Vec<_> = snapshot
                    .pools
                    .iter()
                    .filter(|other| {
                        other.protocol == p.protocol && other.adapter_version == p.adapter_version
                    })
                    .collect();
                group.sort_by(|a, b| a.pool_id.cmp(&b.pool_id));
                let capabilities = xone_protocol_math::capabilities::describe(group[0])?;
                let view = hash(&json!({"schemaVersion":1,"parentViewId":q["quoteViewId"],
                    "reference":snapshot.reference,"protocol":p.protocol,"adapterVersion":p.adapter_version,
                    "stateHash":hash(&group)?,"graphVersion":q["graphVersion"],"capabilities":capabilities}))?;
                views.insert(key.clone(), view);
            }
            if !protocols.contains(&p.protocol) {
                protocols.push(p.protocol.clone());
            }
            if !pools.contains(&p.pool_id) {
                pools.push(p.pool_id.clone());
            }
            steps.push(json!({"routeIndex":i,"hopIndex":j,"poolId":p.pool_id,
                "protocol":p.protocol,"adapterVersion":p.adapter_version,"protocolViewId":views[&key]}));
        }
    }
    if steps.is_empty() || q["protocolViewIds"] != json!(views) {
        return Err("PROJECT_PROTOCOL_VIEW".into());
    }
    let expected = json!({
        "version":"xone-execution-binding/1","chainKey":ctx.chain_key,"mode":q["kind"],
        "planHash":plan["plan_hash"],"executionSelectionHash":null,"requestHash":q["requestHash"],
        "quoteViewId":q["quoteViewId"],"expiresAtMs":ctx.deadline_ms,"caller":ctx.caller,
        "recipient":ctx.recipient,"sellToken":ctx.sell_token,"buyToken":ctx.buy_token,
        "consumedIn":q["consumedIn"],"grossBuyAmount":q["grossBuyAmount"],
        "minBuyAmount":plan["min_buy_amount"],"maxSellAmount":plan["max_sell_amount"],"refund":"0",
        "allowedProtocols":protocols,"touchedPoolIds":pools,"steps":steps,
        "routesHash":hash(routes)?,"costsHash":hash(&q["costs"])?});
    let digest = hash(&expected)?;
    if q["executionBinding"] != expected || q["executionBindingHash"] != digest {
        return Err("PROJECT_EXECUTION_BINDING".into());
    }
    Ok(digest)
}
