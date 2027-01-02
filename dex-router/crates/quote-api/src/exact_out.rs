//! ExactOut has a separate request, commitment, cache and engine identity.
use super::*;
use xone_execution_plan::exact_out::{self as plan, ExactOutPlan, ENGINE};
use xone_optimizer::exact_out::ExactOutAllocation;

/// Recompute all pair labels when fee ranking replaces the original route set.
pub(super) fn pair_path_policies(plan: &ExactOutPlan) -> [(&'static str, &'static str); 8] {
    use xone_protocol_math::aerodrome::{VELODROME_VOLATILE_PROFILE, VOLATILE_PROFILE};
    use xone_routing::exact_out::{funded_pancake_path, funded_volatile_path};

    let routes = &plan.allocation.routes;
    let chain = &plan.context.chain_key;
    let pancake = if routes.len() > 1 && routes.iter().all(|r| funded_pancake_path(chain, &r.edges)) {
        "BSC_ORDERED_SINGLE_FACTORY_COMPLETE_SWAP_PATHS"
    } else {
        xone_protocol_math::capabilities::PANCAKE_V2_SCOPE
    };
    let volatile = |protocol: &str| {
        let selected = routes.first().and_then(|route| route.edges.first());
        if selected.is_none_or(|edge| edge.protocol != protocol)
            || !routes.iter().all(|r| funded_volatile_path(chain, &r.edges))
        {
            return "SINGLE_POOL_OBSERVED_BALANCES";
        }
        match routes.as_slice() {
            [route] if route.edges.len() == 1 => "SINGLE_POOL_OBSERVED_BALANCES",
            [_] => "SIMPLE_PATH_SINGLE_FACTORY_OBSERVED_BALANCES",
            _ => "ORDERED_SINGLE_FACTORY_OBSERVED_BALANCES",
        }
    };
    let v3 = "SIMPLE_PATH_SINGLE_FACTORY_EXTERNAL_CALLBACK_FUNDING";
    let mut policies = [
        ("pancake-v2", pancake),
        (VOLATILE_PROFILE, volatile(VOLATILE_PROFILE)),
        (VELODROME_VOLATILE_PROFILE, volatile(VELODROME_VOLATILE_PROFILE)),
        ("uniswap-v3", v3),
        ("pancake-v3", v3),
        (xone_domain::pancake_bsc_lm::PROFILE, "SINGLE_POOL_EXTERNAL_CALLBACK_FUNDING"),
        (xone_domain::slipstream_context::PROFILE, "SINGLE_POOL_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING"),
        (xone_domain::lfj::PROFILE, "SINGLE_POOL_MINIMUM_TARGET_EXPLICIT_SURPLUS"),
    ];
    let label = if plan::uses_avalanche_lfj_paths(chain, &plan.allocation) {
        if routes.len() > 1 {
            "AVALANCHE_LFJ_ORDERED_ROUTES_EXPLICIT_SURPLUS_EXTERNAL_FUNDING"
        } else {
            "AVALANCHE_LFJ_SINGLE_ROUTE_EXPLICIT_SURPLUS_EXTERNAL_FUNDING"
        }
    } else if plan::uses_base_slipstream_paths(chain, &plan.allocation) {
        if routes.len() > 1 {
            "BASE_SLIPSTREAM_ORDERED_ROUTES_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING"
        } else {
            "BASE_SLIPSTREAM_SINGLE_ROUTE_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING"
        }
    } else if plan::uses_pair_and_v3(chain, &plan.allocation) {
        if routes.len() > 1 {
            "MIXED_PAIR_V3_ORDERED_ROUTES_EXTERNAL_CALLBACK_FUNDING"
        } else {
            "MIXED_PAIR_V3_SINGLE_ROUTE_EXTERNAL_CALLBACK_FUNDING"
        }
    } else if plan::uses_bsc_lm_paths(&plan.allocation) {
        if routes.len() > 1 {
            "ORDERED_SINGLE_FACTORY_EXTERNAL_CALLBACK_FUNDING"
        } else {
            v3
        }
    } else {
        return policies;
    };
    for (protocol, scope) in &mut policies {
        if routes.iter().flat_map(|route| &route.edges).any(|edge| edge.protocol == *protocol) {
            *scope = label;
        }
    }
    policies
}

pub(super) fn route_settlements(allocation: &ExactOutAllocation) -> Result<Value> {
    let mut settlements = Vec::with_capacity(allocation.routes.len());
    for (route_index, route) in allocation.routes.iter().enumerate() {
        if route.edges.is_empty()
            || route.amounts.len() != route.edges.len() + 1
            || route.tokens.len() != route.amounts.len()
            || (!route.amount_units.is_empty() && route.amount_units.len() != route.amounts.len())
            || route.amounts.first() != Some(&route.amount_in)
            || route.amounts.last() != Some(&route.amount_out)
            || route.output_target() > &route.amount_out
        {
            return Err(err("EXACT_OUT_SETTLEMENT_MISMATCH"));
        }
        route.validate_intermediate_transfer_fees()?;
        let zero = Amount::zero();
        let unit = |index| route.amount_units.get(index).map_or("token-atom", String::as_str);
        let mut hops = Vec::with_capacity(route.edges.len());
        let mut surplus_entries = 0;
        for (index, edge) in route.edges.iter().enumerate() {
            let next = index + 1;
            let token = &route.tokens[next];
            let onward = &route.amounts[next];
            let final_hop = next == route.edges.len();
            let surplus = if final_hop {
                &zero
            } else if let Some(surplus) = route.intermediate_surplus.get(token) {
                surplus_entries += 1;
                surplus
            } else {
                &zero
            };
            let fee = route.intermediate_transfer_fees.get(&index);
            let delivered = if let Some(fee) = fee {
                Amount::checked(&onward.0 - &fee.0)?
            } else {
                Amount::checked(&onward.0 + &surplus.0)?
            };
            let mut hop = json!({
                "poolId":edge.pool_id, "tokenIn":route.tokens[index], "tokenOut":token,
                "amountIn":route.amounts[index], "amountDelivered":delivered,
                "inputUnit":unit(index), "outputUnit":unit(next),
            });
            if !final_hop {
                hop["nextHopInput"] = if fee.is_some() { json!(delivered) } else { json!(onward) };
                hop["intermediateSurplus"] = json!(surplus);
            }
            if let Some(fee) = fee {
                hop["amountDebited"] = json!(onward);
                hop["intermediateTransferFee"] = json!(fee);
            }
            if let Some(prior_fee) = index.checked_sub(1).and_then(|hop| route.intermediate_transfer_fees.get(&hop)) {
                hop["amountInAfterTransferFee"] = json!(Amount::checked(&route.amounts[index].0 - &prior_fee.0)?);
            }
            hops.push(hop);
        }
        if surplus_entries != route.intermediate_surplus.len() {
            return Err(err("EXACT_OUT_SETTLEMENT_MISMATCH"));
        }
        settlements.push(json!({
            "routeIndex":route_index, "hops":hops, "targetOutput":route.output_target(),
            "outputSurplus":Amount::checked(&route.amount_out.0 - &route.output_target().0)?,
        }));
    }
    Ok(json!(settlements))
}

pub(super) fn settlement_hash(plan_hash: &str, settlements: &Value) -> Result<String> {
    hash(&("exact-out-route-settlement/v1", plan_hash, settlements))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExactOutRequest {
    pub chain_key: String,
    pub kind: String,
    pub sell_token: String,
    pub buy_token: String,
    pub buy_amount: Amount,
    pub max_sell_amount: Amount,
    #[serde(default)]
    pub caller: String,
    #[serde(default)]
    pub recipient: String,
    pub slippage_bps: u16,
    pub verification: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_policy: Option<StatePolicy>,
    pub constraints: Option<Constraints>,
}
impl ExactOutRequest {
    pub fn validate(&self) -> Result<()> {
        if self.kind != "EXACT_OUT" {
            return Err(err("QUOTE_KIND_UNSUPPORTED"));
        }
        if self.buy_amount.0.is_zero()
            || self.max_sell_amount.0.is_zero()
            || !(self.chain_key.starts_with("evm:") || self.chain_key.starts_with("solana:"))
            || self.sell_token == self.buy_token
            || self.slippage_bps > 10000
        {
            return Err(err("INVALID_REQUEST"));
        }
        if self.chain_key.starts_with("solana:")
            && (self.buy_amount.0.bits() > 64 || self.max_sell_amount.0.bits() > 64)
        {
            return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
        }
        let funded = estimate::validate_addresses(
            &self.chain_key, &self.caller, &self.recipient, &self.verification,
        )?;
        for address in [&self.sell_token, &self.buy_token] {
            plan::validate_chain_address(&self.chain_key, address)?;
        }
        if funded {
            for address in [&self.caller, &self.recipient] {
                plan::validate_chain_address(&self.chain_key, address)?;
                if address == xone_domain::singleton::ZERO_ADDRESS {
                    return Err(err("INVALID_REQUEST"));
                }
            }
        }
        if !["FAST", "VERIFIED"].contains(&self.verification.as_str()) {
            return Err(err("VERIFICATION_UNSUPPORTED"));
        }
        check_quote_sources(self.constraints.as_ref())
    }
}
#[derive(Clone)]
pub(super) struct ExactOutCached {
    pub(super) view: Arc<QuoteView>,
    pub(super) plan: ExactOutPlan,
    pub(super) response: Arc<Value>,
    pub(super) expires: u64,
    pub(super) request_hash: String,
    pub(super) refresh: Option<Arc<quote_refresh::State>>,
    pub(super) simulation_evidence: Option<Value>,
    pub(super) shared_node_evidence: BTreeMap<String, Value>,
    pub(super) shared_op_evidence: BTreeMap<String, Value>,
    pub(super) shared_basis: BTreeMap<String, Arc<ExactOutPlan>>,
    pub(super) quote_verification_evidence: Option<Value>,
    pub(super) evm_preparation: Option<evm_preparation::Prepared>,
}

impl QuoteCache<ExactOutCached> {
    pub(super) fn lookup(&self, hash: &str, view: &QuoteView, cutoff: u64) -> Option<quote_cache::Lookup> {
        self.find(hash, |c| c.expires, |c| {
            c.view.source == view.source
                && c.expires > cutoff
                && c.view.is_valid()
                && state_policy::can_reuse_quote(&c.response)
        })
        .map(|(id, c)| {
            let hit = (
                id.clone(),
                c.plan.context.clone(),
                c.plan.plan_hash.clone(),
                c.view.clone(),
                c.expires,
                c.response.clone(),
                c.quote_verification_evidence.clone(),
            );
            (hit, c.refresh.as_ref().and_then(|s| s.hit(c.expires, cutoff)))
        })
    }
}

pub(super) fn missing_state(error: &xone_domain::Error) -> bool {
    use xone_routing::exact_out::{MISSING_RAW_BALANCES, MISSING_V2_SWAP_STATE};
    matches!(
        error.0.as_str(),
        MISSING_V2_SWAP_STATE | MISSING_RAW_BALANCES | "INSUFFICIENT_TICK_DATA"
    )
}

impl Api {
    pub async fn quote_exact_out(&self, request: ExactOutRequest) -> Result<Value> {
        // Preserve the public Rust error contract. HTTP additionally exposes
        // the reason from the very same search, without a second state read.
        self.quote_exact_out_detailed(request, Admission::Admin)
            .await
            .map_err(super::public_quote_error)
    }

    async fn quote_exact_out_detailed(&self, request: ExactOutRequest, admission: Admission<'_>) -> Result<Value> {
        admission.check_request(&request.chain_key, &request.kind, &request.verification, request.constraints.as_ref())?;
        request.validate()?;
        let (budget, _) = estimate::routing_limits(&self.config.config.routing, request.constraints.as_ref())?;
        let pair = Some((request.sell_token.as_str(), request.buy_token.as_str(), budget));
        let queue_key = || hash(&request).map(Some);
        if request.caller.is_empty() {
            return self
                .quote_with_current_view_keyed(&request.chain_key, admission, pair, queue_key, |view, deadline, scope| {
                    self.estimate(request.clone().into(), view, deadline, scope)
                })
                .await;
        }
        let verified_backend = self.verified_backend(
            &request.verification,
            &request.chain_key,
            &request.sell_token,
            &request.buy_token,
        )?;
        self.quote_with_current_view_keyed(&request.chain_key, admission, pair, queue_key, |view, deadline, scope| {
            self.quote_exact_out_at(&request, view, verified_backend.clone(), deadline, scope, None)
        })
        .await
    }

    pub(super) async fn quote_exact_out_at(
        &self,
        request: &ExactOutRequest,
        view: Arc<QuoteView>,
        verified_backend: Option<Arc<local_simulation::LocalSimulation>>,
        deadline: Instant,
        scope: scope_recovery::Quality,
        refresh: Option<Arc<quote_flight::Permit>>,
    ) -> Result<Value> {
        let admission = quote_metrics::Stage::Admission.start();
        let refreshing = refresh.is_some();
        self.check_quote_view(&view, refreshing)?;
        let solana_costs = candidate_costs::solana_enabled(&self.config, &request.chain_key);
        let verified_solana = solana_costs && request.verification == "VERIFIED";
        if verified_solana && !solana_simulation::has_versioned_bank(&view) {
            return Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"));
        }
        let evm_backend = self.evm_simulation_for(&request.chain_key);
        let sim = &self.config.config.simulation;
        let evm_costs = !solana_costs && sim.candidate_cost_max_plans > 0
            && sim.evm_native_valuation(&request.chain_key).is_some();
        let cost_backend = if evm_costs {
            evm_backend
                .map(|b| b.pin_prices())
                .transpose()?
        } else {
            None
        };
        let price_identity = cost_backend.as_ref().and_then(|b| b.price_identity());
        let search_strategy = xone_routing::exact_out::SEARCH_STRATEGY;
        let search_policy_hash = self.search_policy_hash()?;
        let mut identity = json!({"request": request, "view_id": view.view_id,
            "policy": self.config.economic_hash, "engine": ENGINE, "candidate_search": search_strategy,
            "search_policy_hash": search_policy_hash});
        if let Some(price) = price_identity {
            identity["candidate_price_book"] = json!(price);
        }
        scope.bind(&mut identity);
        let request_hash = hash(&identity)?;
        quote_trace::bind(&view, &request_hash, true, false);
        drop(admission);
        let refreshable = (refreshing || self.quote_refresh.is_some()) && quote_refresh::eligible(
            &request.verification, request.state_policy.is_some(), cost_backend.is_some(),
            solana_costs, scope.retained(), scope.truncated,
        );
        if refreshing && !refreshable {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        let (existing, quote_permit) = if let Some(permit) = refresh {
            (None, Some(permit))
        } else {
            self.admit_with_refresh(
                (&request.chain_key, &request_hash),
                deadline,
                verified_backend.is_some(),
                &self.exact_out_cache,
                |cache| {
                    let cutoff = quote_flight::reuse_cutoff(
                        now_ms(),
                        self.config.config.api.quote_timeout_ms,
                        self.config.config.routing.quote_ttl_ms,
                    );
                    cache.lookup(&request_hash, &view, cutoff)
                },
                || (quote_refresh::Request::ExactOut(request.clone()), view.clone()),
            ).await?
        };
        if let Some((id, context, plan_hash, cached_view, expires, response, evidence)) = existing {
            let _binding = quote_metrics::Stage::Binding.start();
            super::execution_binding::verify(&id, &cached_view, &context, &plan_hash, &response)?;
            if verified_backend.is_some() {
                self.recheck_verified_quote(evidence.as_ref(), &cached_view, expires, deadline)
                    .await?;
            }
            self.check_view(&cached_view)?;
            let mut response = Arc::unwrap_or_clone(response);
            super::publish_history_gap_quality(&view, &mut response["quality"]);
            response["quality"]["source"] = json!(view.source);
            self.apply_state_policy(
                &cached_view,
                request.state_policy.as_ref(),
                deadline,
                &mut response,
            )
            .await?;
            if expires <= now_ms() {
                return Err(err("QUOTE_EXPIRED"));
            }
            if let Some(backend) = &cost_backend {
                backend.check_current_prices()?;
            }
            if Instant::now() >= deadline {
                return Err(err("BUDGET_EXHAUSTED"));
            }
            return Ok(response);
        }
        let prepare = quote_metrics::Stage::Prepare.start();
        let verified_backend = self.prepare_verified_backend(
            verified_backend,
            cost_backend.as_ref(),
            &view,
            [&request.caller, &request.recipient],
            deadline,
        ).await?;
        let cost_backend = cost_backend.map(|backend| verified_backend.clone().unwrap_or(backend));
        let worker_permit = quote_permit.clone();
        let traversal_consumed = state_policy::quote_traversal_counter();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let routing = self.config.config.routing.clone();
        let (search_budget, allocation_limits) =
            estimate::routing_limits(&routing, request.constraints.as_ref())?;
        let policy = self.config.economic_hash.clone();
        let worker_view = view.clone();
        let req = request.clone();
        let quote_config = self.config.clone();
        let worker_verifier = verified_backend.clone();
        let solana_verifier = self.solana_sbf.clone().filter(|_| verified_solana);
        let mut cost_model = (solana_costs || evm_costs).then(|| {
            candidate_costs::Model::new(
                self,
                cost_backend.clone(),
                view.clone(),
                cancelled.clone(),
                deadline,
                req.verification == "VERIFIED",
            )
        });
        drop(prepare);
        let task = quote_metrics::spawn_quote(move || {
            let traversal_limit = routing.max_touched_ticks;
            let calculate = || {
                let _permit = worker_permit;
                if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    return Err(err("BUDGET_EXHAUSTED"));
                }
                let funds = xone_routing::Funds {
                    sender: &req.caller,
                    recipient: &req.recipient,
                };
                let verified_scope = worker_verifier.as_ref().map(|verifier| {
                    verifier.verified_route_scope(&quote_config, &worker_view.pools, true)
                });
                let solana_genesis = quote_config.config.chains.iter()
                    .find(|chain| chain.key == req.chain_key)
                    .map(|chain| chain.genesis_hash.as_str())
                    .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
                let admits_ordered = |allocation: &xone_optimizer::exact_out::ExactOutAllocation| {
                    verified_scope.as_ref().is_none_or(|scope| scope.admits_ordered(
                        allocation.routes.iter().map(|route| route.edges.as_slice()),
                    ))
                };
                // The same deadline participates in the plan hash for both stages.
                let mut pinned_context = None;
                let make_context = || -> Result<Context> {
                    let expires = now_ms()
                        .checked_add(routing.quote_ttl_ms)
                        .ok_or_else(|| err("TIMESTAMP_OVERFLOW"))?;
                    Ok(Context {
                        chain_key: req.chain_key.clone(),
                        caller: req.caller.clone(),
                        recipient: req.recipient.clone(),
                        sell_token: req.sell_token.clone(),
                        buy_token: req.buy_token.clone(),
                        slippage_bps: req.slippage_bps,
                        deadline_ms: expires,
                    })
                };
                let candidate_cutoff = crate::state_policy::candidate_refinement_cutoff(deadline);
                let mut pruning = candidate_costs::Pruning::for_model(cost_model.as_ref());
                let search_time = quote_metrics::Stage::Search.start();
                let candidates = xone_routing::exact_out::search_with_candidate_costs(
                    &worker_view.graph,
                    &worker_view.pools,
                    (&req.sell_token, &req.buy_token),
                    (&req.buy_amount, &req.max_sell_amount),
                    search_budget,
                    xone_routing::SearchExecution {
                        max_pools_per_hop: routing.max_pools_per_hop,
                        control: Some(xone_routing::SearchControl {
                            cancel: &cancelled,
                            deadline,
                        }),
                        funds: Some(funds),
                    },
                    xone_routing::SplitRefinement {
                        cutoff: candidate_cutoff,
                        max_splits: allocation_limits.max_splits,
                    },
                    |pool| {
                        (!crate::trident_execution::quote_mode_enabled(
                            &quote_config.config.api, pool, &req.verification, &req.caller, &req.recipient, true,
                        )).then_some("TRIDENT_EXACT_OUT_EXECUTION_UNAVAILABLE")
                            .or_else(|| verified_scope.as_ref().and_then(|scope| scope.exclusion(pool)))
                            .or_else(|| solana_simulation::verified_pool_exclusion(
                                solana_verifier.as_deref(), solana_genesis, pool,
                            ))
                    },
                    &mut |paths| pruning.prices(
                        cost_model.as_mut(), paths, allocation_limits.max_splits, candidate_cutoff,
                        |path| {
                            let Some(allocation) = candidate_costs::Pruning::exact_out(path, &req.buy_amount, &req.max_sell_amount) else {
                                return Ok(None);
                            };
                            if !admits_ordered(&allocation) {
                                return Ok(None);
                            }
                            let context = match &mut pinned_context {
                                Some(context) => context,
                                None => pinned_context.insert(make_context()?),
                            };
                            let Some(plan) = crate::admit_quote_plan(plan::build(
                                context, &allocation, &worker_view.reference, &policy,
                            ))? else {
                                return Ok(None);
                            };
                            Ok(Some(candidate_costs::ordered_exact_out(worker_view.clone(), plan)))
                        },
                    ),
                )?;
                if let Some(reason) = candidates.missing_direct_state {
                    return Err(err(reason));
                }
                drop(search_time);
                pruning.observe_search_limits(
                    candidates.fee_probe_path_limit_hit,
                    candidates.fee_probe_deadline_hit,
                );
                let context = match pinned_context {
                    Some(context) => context,
                    None => make_context()?,
                };
                let expires = context.deadline_ms;
                let refine_until = crate::state_policy::allocation_refinement_cutoff(deadline);
                let mut gross_candidates = (worker_verifier.is_some() && cost_model.is_none())
                    .then(candidate_costs::GrossOrderedCandidates::new);
                let allocation_time = quote_metrics::Stage::Allocation.start();
                let (optimized, cost_ranking, ordered_alternatives) = if cost_model.is_some() || gross_candidates.is_some() {
                    let mut model = cost_model.take();
                    let plan_budget = model.as_mut().map(|model| {
                        let primary = xone_optimizer::primary_path_count(&candidates.candidates);
                        model.reserve_shared_attempts(
                            candidates.candidates[..primary].iter().map(|path| path.edges.as_slice()),
                            allocation_limits.max_splits,
                        );
                        model.set_allocation_cutoff(refine_until, primary, allocation_limits.max_evaluations);
                        model.ordinary_plan_budget()
                    });
                    let optimize = if worker_verifier.as_ref().is_some_and(|verifier| verifier.has_shared_executor(true, true, true)) {
                        xone_optimizer::exact_out::optimize_with_shared_candidate_checks
                    } else if model.as_ref().is_some_and(|m| {
                        m.can_prioritize_exact_out_input(allocation_limits.max_evaluations)
                    }) {
                        xone_optimizer::exact_out::optimize_with_input_ordered_candidate_checks
                    } else {
                        xone_optimizer::exact_out::optimize_with_budgeted_candidate_checks
                    };
                    let scored = optimize(
                        &worker_view.pools,
                        &candidates.candidates,
                        &req.buy_amount,
                        &req.max_sell_amount,
                        allocation_limits,
                        xone_optimizer::RefinementExecution {
                            execution: xone_optimizer::OptimizationExecution {
                                budget: Some((&cancelled, deadline)),
                                funds: Some(funds),
                            },
                            refine_until,
                        },
                        xone_optimizer::cost_scoring::CandidateChecks {
                            priced_seed: candidates.priced_seed,
                            max_plans: plan_budget,
                            evaluate: &mut |allocation| {
                                use xone_optimizer::cost_scoring::CandidateCost;
                                if !admits_ordered(allocation) {
                                    return Ok(CandidateCost::SharedBasisOnly);
                                }
                                let Some(model) = model.as_mut() else {
                                    let admitted = super::admit_quote_plan(plan::validate_candidate(
                                        &context, allocation, &worker_view.reference,
                                    ))?.is_some();
                                    if let Some(gross) = gross_candidates.as_mut().filter(|_| admitted) {
                                        gross.consider(allocation, &allocation.required_input, allocation.gross_output(), true,
                                            |retained: &xone_optimizer::exact_out::ExactOutAllocation| {
                                                retained.routes.iter().map(|r| (&r.edges, r.output_target()))
                                                    .eq(allocation.routes.iter().map(|r| (&r.edges, r.output_target())))
                                            },
                                        );
                                    }
                                    return Ok(if admitted { CandidateCost::Unavailable } else { CandidateCost::ExecutionRejected });
                                };
                                let Some(plan) = super::admit_quote_plan(plan::build(
                                    &context,
                                    allocation,
                                    &worker_view.reference,
                                    &policy,
                                ))? else {
                                    return Ok(CandidateCost::ExecutionRejected);
                                };
                                model.exact_out(plan)
                            },
                        },
                    )
                    .map_err(|error| {
                        super::allocation_search_error(
                            error,
                            candidates.budget_exhausted,
                            candidates.traversal_limit_hit,
                            candidates.insufficient_tick_data,
                        )
                    })?;
                    let (ranking, ordered) = if let Some(model) = model {
                        let selected = plan::build_shared_basis(
                            &context, &scored.optimization.allocation, &worker_view.reference, &policy,
                        )?;
                        let (ranking, ordered) = model.finish(&scored.ranking, &selected.plan_hash);
                        (Some(ranking), ordered)
                    } else {
                        (None, candidate_costs::OrderedComparison::default())
                    };
                    (scored.optimization, ranking, ordered)
                } else {
                    let optimized = xone_optimizer::exact_out::optimize_with_admission(
                        &worker_view.pools,
                        &candidates.candidates,
                        &req.buy_amount,
                        &req.max_sell_amount,
                        allocation_limits,
                        xone_optimizer::RefinementExecution {
                            execution: xone_optimizer::OptimizationExecution {
                                budget: Some((&cancelled, deadline)),
                                funds: Some(funds),
                            },
                            refine_until,
                        },
                        &mut |allocation| {
                            if context.chain_key.starts_with("solana:") {
                                let Some(plan) = super::admit_quote_plan(plan::build(
                                    &context, allocation, &worker_view.reference, &policy,
                                ))? else {
                                    return Ok(false);
                                };
                                return super::preparation::admits_solana_swap_packet(
                                    &candidate_costs::ordered_exact_out(worker_view.clone(), plan),
                                );
                            }
                            super::admit_quote_plan(plan::validate_candidate(
                                &context, allocation, &worker_view.reference,
                            )).map(|admitted| admitted.is_some())
                        },
                    )
                    .map_err(|error| {
                        super::allocation_search_error(
                            error,
                            candidates.budget_exhausted,
                            candidates.traversal_limit_hit,
                            candidates.insufficient_tick_data,
                        )
                    })?;
                    (optimized, None, candidate_costs::OrderedComparison::default())
                };
                let commitment = plan::build_shared_basis(
                    &context,
                    &optimized.allocation,
                    &worker_view.reference,
                    &policy,
                )?;
                let ordered_alternatives = if let Some(gross) = gross_candidates {
                    gross.finish(&commitment.plan_hash, |allocation| {
                        let alternate = plan::build(&context, allocation, &worker_view.reference, &policy)?;
                        Ok(candidate_costs::ordered_exact_out(worker_view.clone(), alternate))
                    })?
                } else {
                    ordered_alternatives
                };
                let evidence_cutoff = crate::state_policy::optional_evidence_cutoff(deadline);
                let can_refine_shared = || {
                    crate::state_policy::optional_evidence_budget_available(&cancelled, evidence_cutoff)
                };
                let shared = crate::shared_candidates::exact_out(
                    &worker_view.pools, &commitment, &optimized.shared_split_candidates,
                    funds, evidence_cutoff, &can_refine_shared,
                )?;
                let (evidence_paths, _) = crate::objective_bounds::retained_candidate_paths(
                    candidates.candidates.iter().map(|path| path.edges.as_slice()),
                    candidates.candidates.deferred(),
                );
                if commitment.allocation.required_input > commitment.allocation.input_budget
                    && shared.is_empty()
                {
                    return Err(err(if optimized.budget_exhausted || shared.budget_exhausted() || !can_refine_shared() {
                        "BUDGET_EXHAUSTED"
                    } else {
                        "EXACT_OUT_MAX_INPUT"
                    }));
                }
                drop(allocation_time);
                let objective_bounds = crate::objective_bounds::evaluate(
                    &worker_view,
                    (&req.sell_token, &req.buy_token),
                    evidence_paths.iter().copied(),
                    candidates.candidates.len(),
                    xone_optimizer::constant_product_bound::Objective::ExactOut {
                        output: &req.buy_amount,
                        selected_input: &commitment.allocation.required_input,
                    },
                    crate::objective_bounds::BoundSearch::new(
                        search_budget,
                        &cancelled,
                        evidence_cutoff,
                        candidates.budget_exhausted,
                    )
                    .with_excluded_pools(&candidates.excluded_pools),
                    objective_bounds::AllocationBounds {
                        funds: Some(funds),
                        single_route_evaluations: optimized.single_route_evaluations,
                        independent_grid_evaluations: optimized.independent_grid_evaluations,
                        deadline_hit: optimized.refinement_deadline_hit,
                        allocation_limit_hit: optimized.allocation_limit_hit,
                        attained: optimized.attained_amount_bound.clone(),
                        off_grid_evaluations: optimized.off_grid_evaluations,
                        off_grid_pending: optimized.off_grid_pending,
                        selected_outside_grid: optimized.selected_outside_grid,
                    },
                    allocation_limits,
                )?;
                let optional_evidence_deadline_hit = shared.deadline_hit || Instant::now() >= evidence_cutoff;
                if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    return Err(err("BUDGET_EXHAUSTED"));
                }
                Ok((
                    commitment,
                    candidates,
                    pruning,
                    optimized,
                    expires,
                    cost_ranking,
                    ordered_alternatives,
                    objective_bounds,
                    shared,
                    optional_evidence_deadline_hit,
                ))
            };
            state_policy::calculate_quote_traversal(
                traversal_limit, traversal_consumed.as_deref(), deadline, calculate,
            )
        });
        let (
            (
                plan,
                candidates,
                pruning,
                optimized,
                expires,
                cost_ranking,
                ordered_alternatives,
                objective_bounds,
                shared,
                optional_evidence_deadline_hit,
            ),
            traversal_usage,
        ) = quote_metrics::finish_quote(task, deadline).await?;
        let response_time = quote_metrics::Stage::Response.start();
        self.check_view(&view)?;
            if Instant::now() >= deadline {
                return Err(err("BUDGET_EXHAUSTED"));
            }
        let mut identity =
            json!({"request_hash":request_hash,"expires":expires});
        let mut path_policy = BTreeMap::from([
            ("uniswap-v2-complete", "SIMPLE_PATH_SINGLE_FACTORY"),
            ("pancake-v1", "WALLET_FREE_SIMPLE_PATH"),
            ("pancake-v3-lm-context", "SINGLE_POOL_EXTERNAL_CALLBACK_FUNDING"),
            ("aerodrome-slipstream", "WALLET_FREE_SINGLE_POOL_OR_BASE_MIXED_SIMPLE_PATH"),
            ("raydium-cpmm-creator", "SINGLE_POOL_CLASSIC_SPL_CREATOR_FEES"),
            ("raydium-cpmm-legacy", "SINGLE_POOL_CLASSIC_SPL_PRE_CREATOR"),
            ("uniswap-v4", "SINGLE_POOL_ZERO_HOOK_SINGLETON_CL_OUTPUT"),
            ("pancake-infinity-bin", "SINGLE_POOL_COMPLETE_BIN_TREE_OUTPUT"),
            ("pancake-infinity-cl", "SINGLE_POOL_ZERO_HOOK_SINGLETON_CL_OUTPUT"),
            ("uniswap-v4-advanced", "SINGLE_POOL_SINGLETON_CL_SNAPSHOT_OUTPUT"),
            ("pancake-infinity-cl-advanced", "SINGLE_POOL_SINGLETON_CL_SNAPSHOT_OUTPUT"),
            ("balancer-v2-weighted2-equal", "SINGLE_POOL_IMMUTABLE_VAULT_GIVEN_OUT"),
            ("balancer-v2-stable2", "SINGLE_POOL_STANDARD_STABLE_VAULT_GIVEN_OUT"),
            ("balancer-v2-weighted2-static", "SINGLE_POOL_IMMUTABLE_VAULT_GIVEN_OUT"),
            ("balancer-v2-weighted-multi", "SINGLE_POOL_FULL_VECTOR_IMMUTABLE_VAULT_GIVEN_OUT"),
            ("balancer-v2-managed-snapshot", "SINGLE_POOL_MANAGED_WEIGHTED_VAULT_GIVEN_OUT"),
            ("balancer-v2-managed-fees", "SINGLE_POOL_MANAGED_WEIGHTED_BPT_FEE_GIVEN_OUT"),
            ("balancer-v2-managed-aum", "SINGLE_POOL_MANAGED_V2_UNDERLYING_GIVEN_OUT"),
            ("balancer-v2-managed-scheduled", "SINGLE_POOL_MANAGED_V2_UNDERLYING_GIVEN_OUT"),
            ("balancer-v2-managed-bpt", "SINGLE_POOL_MANAGED_V2_BPT_AND_UNDERLYING_GIVEN_OUT"),
            ("balancer-v2-managed-breaker", "SINGLE_POOL_MANAGED_V2_BPT_AND_UNDERLYING_GIVEN_OUT"),
            ("balancer-v2-composable-regular", "SINGLE_POOL_COMPOSABLE_UNDERLYING_GIVEN_OUT"),
            ("balancer-v2-composable-v6", "SINGLE_POOL_COMPOSABLE_V6_BPT_AND_UNDERLYING_GIVEN_OUT"),
            ("raydium-clmm-static", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_SELECTED_FEE_TOKEN"),
            ("raydium-clmm-rewards", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_SELECTED_FEE_TOKEN"),
            ("raydium-clmm-token-fee", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_SELECTED_FEE_TOKEN"),
            ("raydium-clmm-bitmap", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_SELECTED_FEE_TOKEN"),
            ("raydium-clmm-custom-seed", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_SELECTED_FEE_TOKEN"),
            ("raydium-clmm-dynamic", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_SELECTED_FEE_TOKEN"),
            (xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE, "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_LIMIT_ORDERS"),
            (xone_domain::raydium_clmm::ADVANCED_PROFILE, "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT_DYNAMIC_LIMIT_ORDERS"),
            ("orca-whirlpools-static", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT"),
            ("orca-whirlpools-rewards", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT"),
            ("orca-whirlpools-adaptive", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT"),
            ("orca-whirlpools-adaptive-rewards", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT"),
            ("orca-whirlpools-adaptive-dynamic", "SINGLE_POOL_CLASSIC_SPL_EXACT_OUTPUT"),
            ("orca-whirlpools-adaptive-token2022", "SINGLE_POOL_TOKEN2022_NET_EXACT_OUTPUT"),
            ("curve-metausd-direct", "DIRECT_EXACT_OUTPUT_OR_UNDERLYING_MINIMUM_TARGET_EXPLICIT_SURPLUS"),
            (xone_domain::trident::PROFILE, "BENTO_SHARE_PATH_MINIMUM_TARGET"),
        ]);
        path_policy.extend(pair_path_policies(&plan));
        let (evidence_paths, _) = crate::objective_bounds::retained_candidate_paths(
            candidates.candidates.iter().map(|path| path.edges.as_slice()),
            candidates.candidates.deferred(),
        );
        let mut quality = json!({"costRanking":cost_fallback::ranking(true),"budgetExhausted": candidates.budget_exhausted || optimized.budget_exhausted,
                "candidateScope": view.pools.iter().filter(|p| !candidates.excluded_pools.contains_key(&p.pool_id))
                    .map(|p| p.pool_id.clone()).collect::<Vec<_>>(),
                "excludedPools": candidates.excluded_pools, "source": view.source, "historyIndependent": true,
                "optimalityClaim": if optimized.off_grid_evaluations > 0 {
                    "MINIMUM_RAW_INPUT_WITHIN_EVALUATED_ALLOCATIONS"
                } else {
                    "MINIMUM_RAW_INPUT_WITHIN_EVALUATED_ORDERED_GRID"
                },
                "pathPolicy": path_policy,
                "candidateSearch": {
                    "strategy": search_strategy,
                    "executionFeePruning": pruning.disclosure(true),
                    "supplement": candidates.supplement,
                    "retainedPaths": candidates.candidates.len(),
                    "candidatePoolIds": evidence_paths.iter()
                        .flat_map(|path| path.iter())
                        .map(|edge| edge.pool_id.as_str())
                        .collect::<std::collections::BTreeSet<_>>(),
                    "budgetExhausted": candidates.budget_exhausted,
                    "poolLimitHit": candidates.pool_limit_hit,
                    "candidateLimitDropped": candidates.candidate_limit_dropped,
                    "searchWorkLimitHit": candidates.search_work_limit_hit,
                    "traversalLimitHit": candidates.traversal_limit_hit,
                    "traversalBudget": super::candidate_traversal_budget(candidates.traversal),
                    "refinementDeadlineHit": candidates.refinement_deadline_hit,
                    "maxHops": search_budget.max_hops,
                    "maxCandidates": search_budget.max_candidates,
                    "maxExpansions": search_budget.max_expansions,
                    "maxPathEvaluations": search_budget.max_expansions,
                    "maxCandidateEvaluations": search_budget.max_expansions,
                    "maxPoolsPerHop": self.config.config.routing.max_pools_per_hop,
                    "maxLabelsPerTokenPerHop": candidates.max_labels_per_token,
                    "droppedLabels": candidates.dropped_labels,
                    "expansions": candidates.expansions,
                    "pathEvaluations": candidates.evaluations,
                    "candidateEvaluations": candidates.evaluations,
                    "probeParts": search_budget.split_parts
                },
                "allocationSearch": {"evaluations": optimized.evaluations, "exhaustiveWithinGrid": optimized.grid_exhaustive,
                    "maxEvaluations": allocation_limits.max_evaluations,
                    "configuredMaxSplits": allocation_limits.max_splits,
                    "splitParts": allocation_limits.parts,
                    "refinementDeadlineHit": optimized.refinement_deadline_hit,
                    "strategy": if optimized.used_independent_grid { "INDEPENDENT_POOL_INTEGER_GRID_DP_V1" } else { "ORDERED_INTEGER_GRID_V1" },
                    "budgetExhausted": optimized.budget_exhausted},
                "expansions": candidates.expansions, "pathEvaluations": candidates.evaluations});
        objective_bounds.publish(&mut quality);
        super::publish_history_gap_quality(&view, &mut quality);
        super::token_behavior::publish(&view, &mut quality);
        quality["optionalEvidenceDeadlineHit"] = optional_evidence_deadline_hit.into();
        quality["quoteTimeoutMs"] = self.config.config.api.quote_timeout_ms.into();
        if let Some(usage) = traversal_usage {
            super::publish_traversal_budget(&mut quality, usage);
        }
        if let Some(baseline) = optimized
            .single_route_baseline
            .as_ref()
            .and_then(|baseline| {
                objective_bounds::exact_out_baseline(
                    baseline,
                    &plan.allocation.required_input,
                    optimized.single_route_evaluations,
                    candidates.candidates.len(),
                )
            })
        {
            quality["singleRouteBaseline"] = baseline;
        }
        let shared_basis = shared.publish(&mut quality)?;
        let protocol_view_ids = view.protocol_bindings(
            plan.allocation
                .routes
                .iter()
                .flat_map(|r| r.edges.iter().map(|e| e.pool_id.as_str())),
        )?;
        let settlements = route_settlements(&plan.allocation)?;
        let settlement_hash = settlement_hash(&plan.plan_hash, &settlements)?;
        let mut response = json!({
            "protocolViewIds":protocol_view_ids,
            "requestHash": request_hash, "kind": "EXACT_OUT",
            "chainKey": request.chain_key, "snapshotRef": view.reference,
            "ownerService": view.reference.owner_service, "onlineGeneration": view.reference.online_generation,
            "scopeHash": view.reference.scope_hash, "quoteViewId": view.view_id, "graphVersion": view.graph_version,
            "engineVersion": ENGINE, "economicPolicyHash": self.config.economic_hash,
            "searchPolicyHash": search_policy_hash,
            "searchPolicyLimits": self.search_policy_limits(),
            "configRelease": self.config.release, "buyAmount": plan.allocation.target_output,
            "grossBuyAmount": plan.allocation.gross_output(), "minBuyAmount": plan.min_buy_amount,
            "outputSurplus": Amount(&plan.allocation.gross_output().0 - &plan.allocation.target_output.0),
            "intermediateSurplus": plan.allocation.intermediate_surplus()?,
            "requiredSellAmount": plan.allocation.required_input, "consumedIn": plan.allocation.required_input,
            "inputBudget": plan.allocation.input_budget, "maxSellAmount": plan.max_sell_amount,
            "unusedInputBudget": plan.allocation.unused_input_budget, "refund": "0",
            "netSellAmountEstimate": Value::Null, "costs": cost_fallback::costs(&self.config.config.routing.route_activation_cost),
            "routes": plan.allocation.routes, "planHash": plan.plan_hash,
            "routeSettlements": settlements, "routeSettlementHash": settlement_hash,
            "verification": {"level": "INDICATIVE", "success": false, "reason": "INDEPENDENT_SIMULATION_UNAVAILABLE"},
            "validity": {"expiresAtMs": expires, "canonicalEpoch": view.reference.canonical_epoch},
            "quality": quality
        });
        if let Some(mut ranking) = cost_ranking {
            if expires <= now_ms() {
                return Err(err("QUOTE_EXPIRED"));
            }
            if ranking["simulationBudgetExhausted"] == true {
                response["quality"]["budgetExhausted"] = true.into();
            }
            if let Some(comparison) = candidate_costs::disclose(
                &mut response,
                &ranking,
                &plan.context,
                &plan.plan_hash,
                &plan.allocation.required_input,
                plan.allocation.gross_output(),
            )? {
                ranking["solanaSingleRouteComparison"] = comparison;
            }
            candidate_costs::bind_solana_fee(&mut identity, Some(&ranking))?;
            if ranking["costAdjustmentApplied"] == true {
                response["quality"]["optimalityClaim"] =
                    candidate_costs::fee_claim(&ranking, optimized.off_grid_evaluations > 0).into();
            }
            response["quality"]["costRanking"] = ranking;
        }
        let mut cached = ExactOutCached {
            view: view.clone(),
            plan,
            response: Arc::new(response),
            expires,
            request_hash,
            refresh: refreshable.then(|| quote_refresh::State::new(&self.config)),
            simulation_evidence: None,
            shared_node_evidence: BTreeMap::new(),
            shared_op_evidence: BTreeMap::new(),
            shared_basis,
            quote_verification_evidence: None,
            evm_preparation: None,
        };
        if cached.response["quality"]["sharedSuffix"].is_object() {
            let supported = evm_backend.is_some_and(|backend| {
                backend.supports_shared_suffix(&self.config, &cached.clone().into())
            });
            Arc::make_mut(&mut cached.response)["quality"]["sharedSuffix"]["executionSupported"] = supported.into();
        }
        if cached.response["quality"]["sharedPrefix"].is_object()
            && evm_backend.is_some_and(|backend| {
                backend.supports_shared_prefix(&self.config, &cached.clone().into())
            })
        {
            Arc::make_mut(&mut cached.response)["quality"]["sharedPrefix"]["executionSupported"] = true.into();
        }
        if cached.response["quality"]["sharedDag"].is_object()
            && evm_backend.is_some_and(|backend| {
                backend.supports_shared_dag(&self.config, &cached.clone().into())
            })
        {
            Arc::make_mut(&mut cached.response)["quality"]["sharedDag"]["executionSupported"] = true.into();
        }
        if verified_backend.is_some() || cost_backend.is_some() || !optimized.ordered_execution_available {
            let (evidence, replacement) = self
                .finalize_quote_execution(
                    verified_backend,
                    cost_backend.as_ref(),
                    cached.clone().into(),
                    ordered_alternatives,
                    optimized.ordered_execution_available,
                    // Preserve the simulation selection's pre-finalization snapshot.
                    Arc::make_mut(&mut cached.response),
                    deadline,
                )
                .await?;
            if let Some(replacement) = replacement {
                let local_simulation::Selection::ExactOut(replacement) = replacement else {
                    return Err(err("CANDIDATE_COST_DISCLOSURE_BINDING"));
                };
                cached.plan = replacement.plan;
                cached.shared_basis.clear();
            }
            cached.quote_verification_evidence = evidence;
        }
        let response = Arc::make_mut(&mut cached.response);
        if verified_solana {
            cached.quote_verification_evidence = Some(solana_simulation::verify_quote(
                self,
                &view,
                &cached.plan.context,
                expires,
                response,
            )?);
        }
        cost_fallback::publish_amount(response, &cached.plan.context.sell_token)?;
        super::quote_budget::publish(&mut response["quality"]);
        scope.publish(&mut response["quality"]);
        identity["plan_hash"] = cached.plan.plan_hash.clone().into();
        drop(response_time);
        let binding = quote_metrics::Stage::Binding.start();
        super::execution_binding::publish(&view, &cached.plan.context, response)?;
        let quote_id = super::quote_verification::bind_quote_id(identity, response)?;
        self.apply_state_policy(
            &view,
            request.state_policy.as_ref(),
            deadline,
            response,
        )
        .await?;
        if let Some(backend) = &cost_backend {
            backend.check_current_prices()?;
        }
        if solana_costs {
            self.check_quote_prices(response)?;
        }
        let response = response.clone();
        drop(binding);
        #[cfg(test)]
        if refreshing {
            if let Some(hook) = &self.refresh_before_publish {
                hook().await?;
            }
        }
        let cache_lock = quote_metrics::Stage::CacheLock.start();
        let cache = self.exact_out_cache.lock().map_err(|_| err("CACHE_LOCK"))?;
        drop(cache_lock);
        let _publish = quote_metrics::Stage::Publish.start();
        self.check_quote_view(&view, refreshing)?;
        if expires <= now_ms() {
            return Err(err("QUOTE_EXPIRED"));
        }
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let retired = cache_gc::insert_quote(
            cache, quote_id, cached, self.quote_cache_capacity(), &request.chain_key, refreshing,
            |entry| (&entry.view.reference.block.chain_key, entry.expires),
        )?;
        drop(retired);
        if !refreshing {
            state_policy::mark_plan_published();
        }
        Ok(response)
    }
    pub(super) fn exact_out_execution(&self, id: &str) -> Result<bool> {
        let cached = self
            .exact_out_cache
            .lock()
            .map_err(|_| err("CACHE_LOCK"))?
            .get(id)
            .cloned();
        if let Some(cached) = cached {
            if cached.expires <= now_ms() {
                return Err(err("QUOTE_EXPIRED"));
            }
            self.check_view(&cached.view)?;
            self.check_quote_prices(&cached.response)?;
            plan::verify(&cached.plan)?;
            return Ok(true);
        }
        Ok(false)
    }
    pub(super) fn exact_out_evidence(&self, id: &str) -> Result<Value> {
        let cache = self.exact_out_cache.lock().map_err(|_| err("CACHE_LOCK"))?;
        let c = cache.get(id).ok_or_else(|| err("UNKNOWN_QUOTE"))?;
        Ok(
            json!({"quote": &*c.response, "execution_plan": c.plan, "expired": c.expires <= now_ms(),
            "snapshot_valid": c.view.is_valid(), "price_current":self.check_quote_prices(&c.response).is_ok(), "simulation_evidence": c.simulation_evidence, "quote_verification_evidence": c.quote_verification_evidence, "shared_node_evidence": c.shared_node_evidence}),
        )
    }
}

pub(super) async fn quote(
    State(api): State<Api>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Json<Value>, HttpError> {
    quote_metrics::respond(
        &api, &headers, &body, quote_metrics::Endpoint::ExactOut,
        |r: &ExactOutRequest| (&r.chain_key, &r.kind, &r.verification, r.constraints.as_ref()),
        |request, admission| respond_exact_out(&api, request, admission),
    ).await
}

pub(super) async fn respond_exact_out(
    api: &Api,
    request: ExactOutRequest,
    admission: Admission<'_>,
) -> std::result::Result<Json<Value>, HttpError> {
    let chain = request.chain_key.clone();
    api.quote_exact_out_detailed(request, admission).await
        .map(Json)
        .map_err(|error| quote_failure(api, &chain, admission, error))
}
