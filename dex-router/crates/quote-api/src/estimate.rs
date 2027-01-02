use super::{exact_out::ExactOutRequest, *};
use std::collections::BTreeSet;
use xone_config::Routing;
use xone_optimizer::{
    constant_product_bound::Objective, OptimizationExecution, OptimizationLimits,
};
use xone_routing::{Budget, SearchControl, SearchExecution};

mod flight;
pub(super) use flight::Flights;

// Legacy ExactIn binds the original spelling of EVM funding addresses, including
// mixed case. Unlike ExactOut and unified quotes, it never required lowercase.
pub(super) fn validate_exact_in_funder(address: &str) -> Result<()> {
    let Some(digits) = address.strip_prefix("0x") else {
        return Err(err("INVALID_REQUEST"));
    };
    if digits.len() != 40
        || !digits.bytes().all(|byte| byte.is_ascii_hexdigit())
        || digits.bytes().all(|byte| byte == b'0')
    {
        return Err(err("INVALID_REQUEST"));
    }
    Ok(())
}

pub(super) fn validate_addresses(
    chain_key: &str,
    caller: &str,
    recipient: &str,
    verification: &str,
) -> Result<bool> {
    let funded = !caller.is_empty();
    if funded == recipient.is_empty() || caller.len() > 128 || recipient.len() > 128 {
        return Err(err("INVALID_REQUEST"));
    }
    if !funded && verification == "VERIFIED" {
        return Err(err("QUOTE_ADDRESSES_REQUIRED"));
    }
    if funded && chain_key.starts_with("solana:") {
        xone_execution_plan::solana_unsigned::validate_payer(caller)
            .map_err(|_| err("INVALID_REQUEST"))?;
        xone_domain::raydium::validate_pubkey(recipient)
            .map_err(|_| err("INVALID_REQUEST"))?;
    }
    Ok(funded)
}

#[derive(Serialize)]
enum Amounts {
    ExactIn { sell: Amount },
    ExactOut { buy: Amount, max_sell: Amount },
}

#[derive(Serialize)]
pub(super) struct Estimate {
    sell_token: String,
    buy_token: String,
    constraints: Option<Constraints>,
    state_policy: Option<StatePolicy>,
    slippage_bps: u16,
    verification: String,
    amounts: Amounts,
}

impl From<QuoteRequest> for Estimate {
    fn from(request: QuoteRequest) -> Self {
        Self {
            sell_token: request.sell_token,
            buy_token: request.buy_token,
            constraints: request.constraints,
            state_policy: request.state_policy,
            slippage_bps: request.slippage_bps,
            verification: request.verification,
            amounts: Amounts::ExactIn {
                sell: request.sell_amount,
            },
        }
    }
}

impl From<ExactOutRequest> for Estimate {
    fn from(request: ExactOutRequest) -> Self {
        Self {
            sell_token: request.sell_token,
            buy_token: request.buy_token,
            constraints: request.constraints,
            state_policy: request.state_policy,
            slippage_bps: request.slippage_bps,
            verification: request.verification,
            amounts: Amounts::ExactOut {
                buy: request.buy_amount,
                max_sell: request.max_sell_amount,
            },
        }
    }
}

impl Api {
    pub(super) async fn estimate(
        &self,
        mut request: Estimate,
        view: Arc<QuoteView>,
        deadline: Instant,
        scope: scope_recovery::Quality,
    ) -> Result<Value> {
        self.check_view(&view)?;
        let config = self.config.clone();
        let limits = request.limits(&config.config.routing)?;
        let traversal = state_policy::quote_traversal_counter();
        let key = flight::Key::new(&request, &view, &config, traversal.as_deref())?;
        let worker_view = view.clone();
        let policy = request.state_policy.take();
        let mut joined = true;
        let flight = self.estimate_flights.subscribe(
            key,
            &self.metrics,
            |release| {
                joined = false;
                self.acquire_quote_capacity_deferred(&view.reference.block.chain_key, release)
            },
            move |cancelled, consumed| {
                calculate_with_limits(
                    request,
                    &worker_view,
                    &config.config.routing,
                    limits,
                    cancelled,
                    deadline,
                    None,
                    Some(consumed),
                )
            },
        )?;
        if joined && self.quote_queue.is_some() {
            drop(state_policy::take_reserved_capacity());
        }
        let queue = joined.then(|| quote_metrics::Stage::Queue.start());
        let mut response = flight.wait(deadline, traversal.as_deref()).await?;
        drop(queue);
        self.check_view(&view)?;
        response["economicPolicyHash"] = json!(self.config.economic_hash);
        response["searchPolicyHash"] = json!(self.search_policy_hash()?);
        response["searchPolicyLimits"] = self.search_policy_limits();
        response["configRelease"] = json!(self.config.release);
        response["quality"]["quoteTimeoutMs"] = self.config.config.api.quote_timeout_ms.into();
        scope.publish(&mut response["quality"]);
        self.apply_state_policy(&view, policy.as_ref(), deadline, &mut response)
            .await?;
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        Ok(response)
    }
}

impl Estimate {
    pub(super) fn limits(&self, routing: &Routing) -> Result<(Budget, OptimizationLimits)> {
        routing_limits(routing, self.constraints.as_ref())
    }
}

pub(super) fn routing_limits(
    routing: &Routing,
    constraints: Option<&Constraints>,
) -> Result<(Budget, OptimizationLimits)> {
    let max_hops = constraints.map_or(routing.max_hops, |c| c.max_hops);
    if max_hops == 0 || max_hops > routing.max_hops {
        return Err(err("INVALID_HOP_LIMIT"));
    }
    let budget = Budget {
        split_parts: if routing.max_splits > 1 {
            routing.split_parts
        } else {
            1
        },
        max_hops,
        max_candidates: routing.max_candidates,
        max_expansions: routing.max_expansions,
    };
    let limits = OptimizationLimits {
        parts: routing.split_parts,
        max_splits: routing.max_splits,
        max_evaluations: routing.allocation_evaluation_limit(),
    };
    Ok((budget, limits))
}

pub(super) fn calculate_with_limits(
    request: Estimate,
    view: &QuoteView,
    routing: &xone_config::Routing,
    (budget, limits): (Budget, OptimizationLimits),
    cancelled: &AtomicBool,
    deadline: Instant,
    funds: Option<xone_routing::Funds<'_>>,
    traversal_consumed: Option<&AtomicU64>,
) -> Result<Value> {
    if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
        return Err(err("BUDGET_EXHAUSTED"));
    }
    let run = || {
        calculate_inner(
            request,
            view,
            budget,
            limits,
            routing.max_pools_per_hop,
            cancelled,
            deadline,
            funds,
        )
    };
    let (mut response, usage) = state_policy::calculate_quote_traversal(
        routing.max_touched_ticks, traversal_consumed, deadline, run,
    )?;
    if let Some(usage) = usage {
        super::publish_traversal_budget(&mut response["quality"], usage);
    }
    super::quote_budget::publish(&mut response["quality"]);
    if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
        return Err(err("BUDGET_EXHAUSTED"));
    }
    Ok(response)
}

fn calculate_inner(
    request: Estimate,
    view: &QuoteView,
    budget: Budget,
    limits: OptimizationLimits,
    max_pools_per_hop: Option<usize>,
    cancelled: &AtomicBool,
    deadline: Instant,
    funds: Option<xone_routing::Funds<'_>>,
) -> Result<Value> {
    let search = SearchExecution {
        max_pools_per_hop,
        control: Some(SearchControl {
            cancel: cancelled,
            deadline,
        }),
        funds,
    };
    let optimize = OptimizationExecution {
        budget: Some((cancelled, deadline)),
        funds,
    };
    let graph_search = |cutoff, truncated| {
        objective_bounds::BoundSearch::new(budget, cancelled, cutoff, truncated)
    };
    let endpoints = (request.sell_token.as_str(), request.buy_token.as_str());
    let (mut response, objective_bounds, single_route_baseline) = match request.amounts {
        Amounts::ExactIn { sell } => {
            let search_time = quote_metrics::Stage::Search.start();
            let candidates = xone_routing::search_with_refinement_cutoff(
                &view.graph,
                &view.pools,
                endpoints,
                &sell,
                budget,
                search,
                xone_routing::SplitRefinement {
                    cutoff: super::state_policy::candidate_refinement_cutoff(deadline),
                    max_splits: limits.max_splits,
                },
            )?;
            drop(search_time);
            let (evidence_paths, _) = objective_bounds::retained_candidate_paths(
                candidates.candidates.iter().map(|path| path.edges.as_slice()),
                candidates.candidates.deferred(),
            );
            let allocation_time = quote_metrics::Stage::Allocation.start();
            let result = xone_optimizer::optimize_with_refinement_cutoff(
                &view.pools,
                xone_optimizer::ExactInCandidates::from_search(&candidates),
                &sell,
                &Amount::zero(),
                limits,
                optimize,
                super::state_policy::allocation_refinement_cutoff(deadline),
            )
            .map_err(|error| {
                super::allocation_search_error(
                    error,
                    candidates.budget_exhausted,
                    candidates.traversal_limit_hit,
                    candidates.insufficient_tick_data,
                )
            })?;
            drop(allocation_time);
            let allocation = result.allocation;
            let evidence_cutoff = super::state_policy::optional_evidence_cutoff(deadline);
            let route_settlements = super::exact_in_settlements(&allocation, &allocation.route_amounts)?;
            let bounds = objective_bounds::evaluate(
                view,
                endpoints,
                evidence_paths.iter().copied(),
                candidates.candidates.len(),
                Objective::ExactIn {
                    input: &sell,
                    selected_output: &allocation.gross_buy_amount,
                },
                graph_search(evidence_cutoff, candidates.budget_exhausted)
                    .with_excluded_pools(&candidates.excluded_pools),
                objective_bounds::AllocationBounds {
                    funds,
                    single_route_evaluations: result.single_route_evaluations,
                    independent_grid_evaluations: result.independent_grid_evaluations,
                    deadline_hit: result.refinement_deadline_hit,
                    allocation_limit_hit: result.allocation_limit_hit,
                    attained: result.attained_amount_bound,
                    off_grid_evaluations: result.off_grid_evaluations,
                    off_grid_pending: result.off_grid_pending,
                    selected_outside_grid: result.selected_outside_grid,
                },
                limits,
            )?;
            let evidence_deadline_hit = Instant::now() >= evidence_cutoff;
            let bindings = view.protocol_bindings(
                allocation
                    .routes
                    .iter()
                    .flat_map(|route| route.path.edges.iter().map(|edge| edge.pool_id.as_str())),
            )?;
            let mut response = json!({
                "kind": "EXACT_IN", "protocolViewIds": bindings, "sellAmount": sell,
                "consumedIn": allocation.sell_amount, "grossBuyAmount": allocation.gross_buy_amount,
                "refund": allocation.refund, "routes": allocation.routes,
                "quality": {
                    "optionalEvidenceDeadlineHit": evidence_deadline_hit,
                    "candidateSearch": {
                        "strategy": xone_routing::EXACT_IN_SEARCH_STRATEGY,
                        "executionFeePruning": candidate_costs::Pruning::default().disclosure(false),
                        "supplement": candidates.supplement,
                        "retainedPaths": candidates.candidates.len(),
                        "budgetExhausted": candidates.budget_exhausted,
                        "poolLimitHit": candidates.pool_limit_hit,
                        "candidateLimitDropped": candidates.candidate_limit_dropped,
                        "searchWorkLimitHit": candidates.search_work_limit_hit,
                        "traversalLimitHit": candidates.traversal_limit_hit,
                        "traversalBudget": super::candidate_traversal_budget(candidates.traversal),
                        "maxHops": budget.max_hops,
                        "maxCandidates": budget.max_candidates,
                        "maxExpansions": budget.max_expansions,
                        "maxPathEvaluations": budget.max_expansions,
                        "maxCandidateEvaluations": budget.max_expansions,
                        "maxPoolsPerHop": max_pools_per_hop,
                        "probeParts": budget.split_parts,
                        "expansions": candidates.expansions,
                        "pathEvaluations": candidates.evaluations,
                        "maxLabelsPerTokenPerHop": candidates.max_labels_per_token,
                        "droppedLabels": candidates.dropped_labels,
                        "prefixEvaluations": candidates.prefix_evaluations,
                        "candidateEvaluations": candidates.prefix_evaluations + candidates.evaluations,
                        "refinementDeadlineHit": candidates.refinement_deadline_hit
                    },
                    "allocationSearch": {
                        "maxEvaluations": limits.max_evaluations,
                        "configuredMaxSplits": limits.max_splits,
                        "splitParts": limits.parts,
                        "evaluations": result.evaluations, "exhaustiveWithinGrid": result.grid_exhaustive,
                        "budgetExhausted": result.budget_exhausted,
                        "strategy": if result.used_independent_grid { "INDEPENDENT_POOL_INTEGER_GRID_DP_V1" } else { "ORDERED_INTEGER_GRID_V1" },
                        "refinementDeadlineHit": result.refinement_deadline_hit
                    },
                    "excludedPools": candidates.excluded_pools,
                    "candidatePoolIds": evidence_paths.iter()
                        .flat_map(|path| path.iter())
                        .map(|edge| edge.pool_id.as_str())
                        .collect::<BTreeSet<_>>()
                }
            });
            if let Some(settlements) = route_settlements {
                response["routeSettlements"] = settlements;
            }
            response["quality"]["candidateScope"] = json!(view.pools.iter()
                .filter(|pool| !candidates.excluded_pools.contains_key(&pool.pool_id))
                .map(|pool| &pool.pool_id)
                .collect::<Vec<_>>());
            (
                response,
                bounds,
                result
                    .single_route_baseline
                    .as_ref()
                    .and_then(|baseline| {
                        objective_bounds::exact_in_baseline(
                            baseline,
                            &allocation.gross_buy_amount,
                            result.single_route_evaluations,
                            candidates.candidates.len(),
                        )
                    }),
            )
        }
        Amounts::ExactOut { buy, max_sell } => {
            let search_time = quote_metrics::Stage::Search.start();
            let candidates = xone_routing::exact_out::search_with_refinement_cutoff(
                &view.graph,
                &view.pools,
                endpoints,
                (&buy, &max_sell),
                budget,
                search,
                xone_routing::SplitRefinement {
                    cutoff: super::state_policy::candidate_refinement_cutoff(deadline),
                    max_splits: limits.max_splits,
                },
            )?;
            drop(search_time);
            let allocation_time = quote_metrics::Stage::Allocation.start();
            let result = xone_optimizer::exact_out::optimize_with_refinement_cutoff(
                &view.pools,
                &candidates.candidates,
                &buy,
                &max_sell,
                limits,
                optimize,
                super::state_policy::allocation_refinement_cutoff(deadline),
            )
            .map_err(|error| {
                super::allocation_search_error(
                    error,
                    candidates.budget_exhausted,
                    candidates.traversal_limit_hit,
                    candidates.insufficient_tick_data,
                )
            })?;
            drop(allocation_time);
            let (evidence_paths, _) = objective_bounds::retained_candidate_paths(
                candidates.candidates.iter().map(|path| path.edges.as_slice()),
                candidates.candidates.deferred(),
            );
            let allocation = result.allocation;
            let evidence_cutoff = super::state_policy::optional_evidence_cutoff(deadline);
            let bounds = objective_bounds::evaluate(
                view,
                endpoints,
                evidence_paths.iter().copied(),
                candidates.candidates.len(),
                Objective::ExactOut {
                    output: &buy,
                    selected_input: &allocation.required_input,
                },
                graph_search(evidence_cutoff, candidates.budget_exhausted)
                    .with_excluded_pools(&candidates.excluded_pools),
                objective_bounds::AllocationBounds {
                    funds,
                    single_route_evaluations: result.single_route_evaluations,
                    independent_grid_evaluations: result.independent_grid_evaluations,
                    deadline_hit: result.refinement_deadline_hit,
                    allocation_limit_hit: result.allocation_limit_hit,
                    attained: result.attained_amount_bound,
                    off_grid_evaluations: result.off_grid_evaluations,
                    off_grid_pending: result.off_grid_pending,
                    selected_outside_grid: result.selected_outside_grid,
                },
                limits,
            )?;
            let evidence_deadline_hit = Instant::now() >= evidence_cutoff;
            let bindings = view.protocol_bindings(
                allocation
                    .routes
                    .iter()
                    .flat_map(|route| route.edges.iter().map(|edge| edge.pool_id.as_str())),
            )?;
            let mut response = json!({
                "kind": "EXACT_OUT", "protocolViewIds": bindings, "buyAmount": buy,
                "requiredSellAmount": allocation.required_input, "grossBuyAmount": allocation.gross_output(),
                "minBuyAmount": allocation.target_output,
                "outputSurplus": Amount(&allocation.gross_output().0 - &allocation.target_output.0),
                "intermediateSurplus": allocation.intermediate_surplus()?,
                "routeSettlements": super::exact_out::route_settlements(&allocation)?,
                "unusedInputBudget": allocation.unused_input_budget, "routes": allocation.routes,
                "quality": {
                    "optionalEvidenceDeadlineHit": evidence_deadline_hit,
                    "candidateSearch": {
                        "strategy": xone_routing::exact_out::SEARCH_STRATEGY,
                        "executionFeePruning": candidate_costs::Pruning::default().disclosure(true),
                        "supplement": candidates.supplement,
                        "retainedPaths": candidates.candidates.len(),
                        "budgetExhausted": candidates.budget_exhausted,
                        "poolLimitHit": candidates.pool_limit_hit,
                        "candidateLimitDropped": candidates.candidate_limit_dropped,
                        "searchWorkLimitHit": candidates.search_work_limit_hit,
                        "traversalLimitHit": candidates.traversal_limit_hit,
                        "traversalBudget": super::candidate_traversal_budget(candidates.traversal),
                        "maxHops": budget.max_hops,
                        "maxCandidates": budget.max_candidates,
                        "maxExpansions": budget.max_expansions,
                        "maxPathEvaluations": budget.max_expansions,
                        "maxPoolsPerHop": max_pools_per_hop,
                        "probeParts": budget.split_parts,
                        "expansions": candidates.expansions,
                        "pathEvaluations": candidates.evaluations,
                        "candidateEvaluations": candidates.evaluations,
                        "maxCandidateEvaluations": budget.max_expansions,
                        "maxLabelsPerTokenPerHop": candidates.max_labels_per_token,
                        "droppedLabels": candidates.dropped_labels,
                        "refinementDeadlineHit": candidates.refinement_deadline_hit
                    },
                    "allocationSearch": {
                        "maxEvaluations": limits.max_evaluations,
                        "configuredMaxSplits": limits.max_splits,
                        "splitParts": limits.parts,
                        "evaluations": result.evaluations, "exhaustiveWithinGrid": result.grid_exhaustive,
                        "budgetExhausted": result.budget_exhausted,
                        "strategy": if result.used_independent_grid { "INDEPENDENT_POOL_INTEGER_GRID_DP_V1" } else { "ORDERED_INTEGER_GRID_V1" },
                        "refinementDeadlineHit": result.refinement_deadline_hit
                    },
                    "excludedPools": candidates.excluded_pools,
                    "candidatePoolIds": evidence_paths.iter()
                        .flat_map(|path| path.iter())
                        .map(|edge| edge.pool_id.as_str())
                        .collect::<BTreeSet<_>>()
                }
            });
            response["inputBudget"] = json!(allocation.input_budget);
            response["maxSellAmount"] = json!(max_sell);
            response["refund"] = json!("0");
            let shared_curve_routes = allocation.routes.iter().enumerate()
                .filter(|(_, route)| xone_routing::exact_out::reprices_shared_curve_base(&route.edges))
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            if !shared_curve_routes.is_empty() {
                response["quality"]["sharedCurveExactOut"] = json!({
                    "routeIndices": shared_curve_routes,
                    "modelSettlementReplayed": true,
                    "minimumInputProven": false,
                    "maxRepricingsPerRoute": xone_routing::exact_out::MAX_SHARED_CURVE_REPRICINGS,
                });
            }
            response["quality"]["candidateScope"] = json!(view.pools.iter()
                .filter(|pool| !candidates.excluded_pools.contains_key(&pool.pool_id))
                .map(|pool| &pool.pool_id)
                .collect::<Vec<_>>());
            (
                response,
                bounds,
                result
                    .single_route_baseline
                    .as_ref()
                    .and_then(|baseline| {
                        objective_bounds::exact_out_baseline(
                            baseline,
                            &allocation.required_input,
                            result.single_route_evaluations,
                            candidates.candidates.len(),
                        )
                    }),
            )
        }
    };
    let quality = &mut response["quality"];
    if let Some(baseline) = single_route_baseline {
        quality["singleRouteBaseline"] = baseline;
    }
    quality["historyIndependent"] = json!(true);
    quality["optimalityClaim"] = json!("HEURISTIC_WITHIN_SCOPE");
    super::publish_history_gap_quality(view, quality);
    super::token_behavior::publish(view, quality);
    quality["source"] = json!(view.source);
    objective_bounds.publish(quality);
    response["chainKey"] = json!(view.reference.block.chain_key);
    response["sellToken"] = json!(endpoints.0);
    response["buyToken"] = json!(endpoints.1);
    response["snapshotRef"] = json!(view.reference);
    response["quoteViewId"] = json!(view.view_id);
    response["graphVersion"] = json!(view.graph_version);
    let policy = view.policy().ok_or_else(|| err("QUOTE_VIEW_POLICY_MISMATCH"))?;
    response["engineVersion"] = json!(if response["kind"] == "EXACT_OUT" {
        policy.exact_out_engine
    } else {
        policy.exact_in_engine
    });
    response["verification"] = json!({
        "level": "INDICATIVE", "success": false, "reason": "AMOUNT_ESTIMATE"
    });
    response["estimateOnly"] = json!(true);
    let net_field = if response["kind"] == "EXACT_OUT" {
        "netSellAmountEstimate"
    } else {
        "netBuyAmountEstimate"
    };
    response[net_field] = Value::Null;
    response["feeAdjustedAmount"] = Value::Null;
    response["unavailableReason"] = "AMOUNT_ESTIMATE_ONLY".into();
    Ok(response)
}
