use super::{
    candidate_costs, err, evm_receipt, hash, json, local_simulation, now_ms, solana_simulation,
    state_policy, Api,
    Instant, QuoteView, Result, Value,
};
use super::candidate_costs::{OrderedComparison, VerificationCandidate};
use std::{borrow::Cow, collections::BTreeMap, sync::Arc};
use xone_config::ConfigSnapshot;
use xone_domain::{singleton::ZERO_ADDRESS, Pool};
use xone_execution_plan::ordered_v2::SplitExecutor;
use xone_execution_plan::v3_swap;
use xone_routing::Edge;
use xone_simulation::evm_fixture::{MIXED_V2_V3_SIMULATOR_VERSION, V3_SWAP_SIMULATOR_VERSION};
use xone_simulation::worker::LocalSimulationBundle;

pub(super) const MAX_VERIFIED_SHARED_EXECUTIONS: usize = 4;

#[derive(Default)]
struct PoolExecutionScope {
    direct: bool,
    multihop: bool,
    split: bool,
    mixed: bool,
}

pub(super) struct VerifiedRouteScope<'a> {
    pools: BTreeMap<&'a str, PoolExecutionScope>,
}

impl<'a> VerifiedRouteScope<'a> {
    pub(super) fn new(
        config: &ConfigSnapshot,
        bundle: &LocalSimulationBundle,
        pools: &'a [Pool],
        exact_out: bool,
    ) -> Self {
        let allowed = config.config.simulation.evm_allowed_targets(&bundle.fixture.state_anchor.chain_key);
        let enabled_split = |executor: &SplitExecutor| {
            allowed.contains(&executor.target) && allowed.contains(&executor.router.target)
        };
        let shared_routers: Vec<_> = [
            bundle.shared_prefix_executor.as_ref(),
            bundle.shared_suffix_executor.as_ref(),
            bundle.shared_dag_executor.as_ref(),
        ]
        .into_iter()
        .flatten()
        .filter(|executor| enabled_split(executor))
        .map(|executor| &executor.router)
        .collect();
        let direct = bundle.executor.as_ref().filter(|executor| allowed.contains(&executor.target));
        let v3 = bundle.v3_executor.as_ref().filter(|executor| allowed.contains(&executor.target));
        let mixed = bundle.mixed_executor.as_ref().filter(|executor| allowed.contains(&executor.target));
        let split = bundle.split_executor.as_ref().filter(|executor| enabled_split(executor));
        let mut admitted = BTreeMap::new();
        for pool in pools {
            let mut scope = if v3.is_some_and(|executor| executor.supports_pool(pool)) {
                PoolExecutionScope { direct: true, multihop: true, split: true, mixed: false }
            } else if bundle.executor.is_none() {
                // The Cancun worker with no Router02 executor uses its
                // single-pool singleton adapter.
                let singleton = super::v4_execution::configuration(&config.config.api, pool)
                    .is_some_and(|(executor, _)| allowed.iter().any(|target| target == executor.address));
                PoolExecutionScope {
                    direct: singleton,
                    ..PoolExecutionScope::default()
                }
            } else {
                PoolExecutionScope {
                    direct: direct.is_some_and(|executor| executor.supports_pool(pool, !exact_out)),
                    multihop: direct.is_some_and(|executor| executor.supports_pool(pool, false)),
                    split: split.is_some_and(|executor| executor.router.supports_pool(pool, false)),
                    mixed: false,
                }
            };
            scope.mixed = mixed.is_some_and(|executor| executor.supports_pool(pool));
            if scope.direct
                || scope.split
                || scope.mixed
                || shared_routers.iter().any(|router| router.supports_pool(pool, false))
            {
                admitted.insert(pool.pool_id.as_str(), scope);
            }
        }
        Self { pools: admitted }
    }

    pub(super) fn exclusion(&self, pool: &Pool) -> Option<&'static str> {
        (!self.pools.contains_key(pool.pool_id.as_str()))
            .then_some("VERIFIED_EXECUTOR_POOL_UNSUPPORTED")
    }

    pub(super) fn admits_ordered<'e>(
        &self,
        paths: impl ExactSizeIterator<Item = &'e [Edge]>,
    ) -> bool {
        let leg_count = paths.len();
        let split = leg_count > 1;
        let mut v3_order = None;
        let mut ordinary = leg_count > 0;
        let mut mixed = (1..=8).contains(&leg_count);
        for path in paths {
            if !(1..=8).contains(&path.len()) {
                return false;
            }
            for edge in path {
                let Some(scope) = self.pools.get(edge.pool_id.as_str()) else { return false; };
                let v3 = edge.protocol == v3_swap::PROFILE;
                ordinary &= *v3_order.get_or_insert(v3) == v3
                    && (!v3 || leg_count <= v3_swap::MAX_LEGS)
                    && if split { scope.split } else if path.len() > 1 { scope.multihop } else { scope.direct };
                mixed &= scope.mixed;
            }
        }
        ordinary || mixed
    }
}

pub(super) fn mark_shared_basis(quality: &mut Value) -> Result<()> {
    let basis = quality.as_object_mut().and_then(|fields| fields.remove("orderedExecution"));
    quality["sharedBasis"] = basis.ok_or_else(|| err("EXECUTION_SELECTION_HASH_MISMATCH"))?;
    quality["orderedExecutionAvailable"] = false.into();
    Ok(())
}

pub(super) fn bind_quote_id(identity: Value, quote: &mut Value) -> Result<String> {
    let id = quote_id(identity, quote)?;
    quote["quoteId"] = id.clone().into();
    Ok(id)
}

pub(super) fn quote_id(mut identity: Value, quote: &Value) -> Result<String> {
    let bad = || err("QUOTE_EXECUTION_BINDING_MISMATCH");
    let plan_hash = quote["planHash"].as_str().filter(|hash| !hash.is_empty()).ok_or_else(bad)?;
    if identity["plan_hash"] != plan_hash || identity["request_hash"] != quote["requestHash"]
        || identity["expires"] != quote["validity"]["expiresAtMs"]
    {
        return Err(bad());
    }
    let binding_hash = quote["executionBindingHash"].as_str().filter(|s| !s.is_empty()).ok_or_else(bad)?;
    identity["execution_binding_hash"] = binding_hash.into();
    let exact_out = quote["kind"] == "EXACT_OUT";
    let mut settlement_basis = quote;
    if let Some(selected) = quote.get("executionSelectionHash") {
        let selection = &quote["quality"]["costRanking"]["executionSelection"];
        if !selected.is_string()
            || selection["selectionHash"] != *selected
            || selection["basisPlanHash"] != plan_hash
        {
            return Err(err("EXECUTION_SELECTION_HASH_MISMATCH"));
        }
        identity["execution_selection_hash"] = selected.clone();
        settlement_basis = quote["quality"].get("orderedExecution")
            .or_else(|| quote["quality"].get("sharedBasis"))
            .filter(|basis| basis["planHash"] == plan_hash)
            .ok_or_else(bad)?;
        if quote.get("routeSettlementHash").is_some() || quote.get("routeSettlements").is_some() {
            return Err(bad());
        }
    }
    match (settlement_basis.get("routeSettlements"), settlement_basis.get("routeSettlementHash")) {
        (Some(settlements), Some(digest)) if settlements.is_array() => {
            let expected = if exact_out {
                super::exact_out::settlement_hash(plan_hash, settlements)?
            } else {
                super::exact_in_settlement_hash(plan_hash, settlements)?
            };
            if *digest != expected {
                return Err(bad());
            }
            identity["route_settlement_hash"] = expected.into();
        }
        (None, None) if !exact_out => {}
        _ => return Err(bad()),
    }
    if quote["verification"]["level"] == "VERIFIED" {
        let verification = &quote["verification"];
        let execution_block = &verification["executionContextBlockHash"];
        if !execution_block.is_string()
            || verification["planHash"] != plan_hash
            || verification["executionSelectionHash"] != quote["executionSelectionHash"]
            || identity.get("execution_selection_hash").is_some()
                && quote["quality"]["costRanking"]["executionSelection"]["executionBlockHash"] != *execution_block
        {
            return Err(err("EXECUTION_SELECTION_HASH_MISMATCH"));
        }
        identity["verified_execution_block_hash"] = execution_block.clone();
        let evidence_id = verification["evidenceId"].as_str()
            .filter(|id| !id.is_empty()).ok_or_else(bad)?;
        let evidence_key = if solana_simulation::is_verified_quote(quote) {
            "verified_solana_evidence_id"
        } else {
            "verified_evm_evidence_id"
        };
        identity[evidence_key] = evidence_id.into();
    }
    let digest = hash(&identity)?;
    let id = if exact_out {
        format!("xo-{digest}")
    } else {
        digest
    };
    Ok(id)
}

#[cfg(test)]
fn settlement_quote(kind: &str) -> Value {
    let settlements = json!([{"routeIndex":0}]);
    let digest = if kind == "EXACT_OUT" {
        super::exact_out::settlement_hash("same plan", &settlements)
    } else {
        super::exact_in_settlement_hash("same plan", &settlements)
    }.unwrap();
    json!({
        "kind":kind,"planHash":"same plan","requestHash":"same request","executionBindingHash":"bound",
        "validity":{"expiresAtMs":1000},
        "routeSettlements":settlements,"routeSettlementHash":digest,
    })
}

#[test]
fn quote_ids_bind_the_final_selection_for_both_amount_directions() {
    let identity = json!({"plan_hash":"same plan", "expires":1000, "request_hash":"same request"});
    for (kind, prefix) in [("EXACT_IN", ""), ("EXACT_OUT", "xo-")] {
        let mut ordered = settlement_quote(kind);
        let ordered_id = bind_quote_id(identity.clone(), &mut ordered).unwrap();
        let mut with_settlement = identity.clone();
        with_settlement["execution_binding_hash"] = ordered["executionBindingHash"].clone();
        with_settlement["route_settlement_hash"] = ordered["routeSettlementHash"].clone();
        assert_eq!(ordered_id, format!("{prefix}{}", hash(&with_settlement).unwrap()));
        let mut shared = ordered.clone();
        let fields = shared.as_object_mut().unwrap();
        let settlements = fields.remove("routeSettlements").unwrap();
        let digest = fields.remove("routeSettlementHash").unwrap();
        shared["executionSelectionHash"] = "first".into();
        shared["quality"] = json!({
            "orderedExecution":{"planHash":"same plan","routeSettlements":settlements,"routeSettlementHash":digest},
            "costRanking":{"executionSelection":{"selectionHash":"first","basisPlanHash":"same plan"}},
        });
        let first_id = bind_quote_id(identity.clone(), &mut shared).unwrap();
        assert_ne!(first_id, ordered_id);
        assert_eq!(shared["quoteId"], first_id);

        shared["executionSelectionHash"] = "second".into();
        assert_eq!(
            bind_quote_id(identity.clone(), &mut shared).unwrap_err().0,
            "EXECUTION_SELECTION_HASH_MISMATCH"
        );
        shared["quality"]["costRanking"]["executionSelection"]["selectionHash"] = "second".into();
        let second_id = bind_quote_id(identity.clone(), &mut shared).unwrap();
        assert_ne!(second_id, first_id);
        assert_eq!(shared["quoteId"], second_id);
        mark_shared_basis(&mut shared["quality"]).unwrap();
        assert_eq!(bind_quote_id(identity.clone(), &mut shared).unwrap(), second_id);

        shared["quality"]["sharedBasis"]["routeSettlements"][0]["routeIndex"] = 1.into();
        assert_eq!(bind_quote_id(identity.clone(), &mut shared).unwrap_err().0, "QUOTE_EXECUTION_BINDING_MISMATCH");
        ordered["planHash"] = "superseded plan".into();
        assert_eq!(bind_quote_id(identity.clone(), &mut ordered).unwrap_err().0, "QUOTE_EXECUTION_BINDING_MISMATCH");
    }
}

#[test]
fn verified_quote_ids_bind_the_observed_successor_for_ordered_and_shared_execution() {
    let identity = json!({"plan_hash":"same plan", "expires":1000, "request_hash":"same request"});
    for kind in ["EXACT_IN", "EXACT_OUT"] {
        let mut quote = settlement_quote(kind);
        quote["verification"] = json!({"level":"VERIFIED","planHash":"same plan",
            "executionContextBlockHash":"first","evidenceId":"proof"});
        let first = bind_quote_id(identity.clone(), &mut quote).unwrap();
        quote["verification"]["executionContextBlockHash"] = "second".into();
        let second = bind_quote_id(identity.clone(), &mut quote).unwrap();
        assert_ne!(first, second);
        quote["verification"]["evidenceId"] = "other proof".into();
        assert_ne!(bind_quote_id(identity.clone(), &mut quote).unwrap(), second);

        quote["executionSelectionHash"] = "shared".into();
        let fields = quote.as_object_mut().unwrap();
        let settlements = fields.remove("routeSettlements").unwrap();
        let digest = fields.remove("routeSettlementHash").unwrap();
        quote["quality"]["orderedExecution"] =
            json!({"planHash":"same plan","routeSettlements":settlements,"routeSettlementHash":digest});
        quote["quality"]["costRanking"]["executionSelection"] =
            json!({"selectionHash":"shared","executionBlockHash":"first","basisPlanHash":"same plan"});
        assert_eq!(
            bind_quote_id(identity.clone(), &mut quote).unwrap_err().0,
            "EXECUTION_SELECTION_HASH_MISMATCH"
        );
        quote["quality"]["costRanking"]["executionSelection"]["executionBlockHash"] = "second".into();
        assert_eq!(bind_quote_id(identity.clone(), &mut quote).unwrap_err().0, "EXECUTION_SELECTION_HASH_MISMATCH");
        quote["verification"]["executionSelectionHash"] = "shared".into();
        assert_ne!(bind_quote_id(identity.clone(), &mut quote).unwrap(), second);
    }
}

pub(super) fn is_verified_router_execution(quote: &Value) -> bool {
    let verification = &quote["verification"];
    verification["level"] == "VERIFIED"
        && matches!(verification["simulatorVersion"].as_str(),
            Some(xone_simulation::evm_fixture::ATOMIC_V2_CANCUN_SIMULATOR_VERSION
                | xone_simulation::evm_fixture::ATOMIC_V2_PRAGUE_SIMULATOR_VERSION
                | xone_simulation::evm_fixture::ATOMIC_V2_OSAKA_SIMULATOR_VERSION
                | MIXED_V2_V3_SIMULATOR_VERSION
                | V3_SWAP_SIMULATOR_VERSION))
        && verification["executionSelectionHash"] == quote["executionSelectionHash"]
}

impl Api {
    pub(super) fn verified_backend(
        &self,
        verification: &str,
        chain: &str,
        sell: &str,
        buy: &str,
    ) -> Result<Option<Arc<local_simulation::LocalSimulation>>> {
        if verification != "VERIFIED" {
            return Ok(None);
        }
        if chain.starts_with("solana:") {
            if candidate_costs::solana_enabled(&self.config, chain)
                && self.solana_sbf.as_ref().is_some_and(|engine| engine.uses_rpc_capture())
            {
                return Ok(None);
            }
            return Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"));
        }
        let backend = self.evm_simulation_for(chain).filter(|backend| {
            let env = &backend.fixture().execution_environment;
            self.config.config.simulation.evm_fork_verified(chain, &env.fork)
                && sell != ZERO_ADDRESS
                && buy != ZERO_ADDRESS
                && !backend.has_op_source()
                && env.atomic_v2_simulator_version().is_some()
                && env.parent_beacon_block_root.is_some()
        });
        backend
            .cloned()
            .map(Some)
            .ok_or_else(|| err("INDEPENDENT_SIMULATION_UNAVAILABLE"))
    }

    pub(super) async fn finalize_quote_execution(
        &self,
        verified_backend: Option<Arc<local_simulation::LocalSimulation>>,
        cost_backend: Option<&Arc<local_simulation::LocalSimulation>>,
        selected: local_simulation::Selection,
        ordered: OrderedComparison,
        ordered_execution_available: bool,
        response: &mut Value,
        deadline: Instant,
    ) -> Result<(Option<Value>, Option<local_simulation::Selection>)> {
        let _simulation = crate::quote_metrics::Stage::Simulation.start();
        let mut comparison = if let Some(backend) = cost_backend.filter(|_| {
            ordered_execution_available
                && (verified_backend.is_none()
                    || response["quality"]["costRanking"]["costAdjustmentApplied"] == true)
        }) {
            let verified_limit = verified_backend
                .as_ref()
                .map(|_| MAX_VERIFIED_SHARED_EXECUTIONS);
            let cost_deadline = if verified_limit.is_some() {
                state_policy::candidate_refinement_cutoff(deadline)
            } else {
                state_policy::allocation_refinement_cutoff(deadline)
            };
            candidate_costs::disclose_shared_comparisons(
                &self.config,
                backend,
                selected.clone(),
                cost_deadline,
                response,
                verified_limit,
                true,
            )
            .await?
        } else {
            candidate_costs::SharedComparisonResult::default()
        };
        let Some(backend) = verified_backend else {
            if !ordered_execution_available {
                let fee_budget_exhausted =
                    response["quality"]["costRanking"]["simulationBudgetExhausted"] == true;
                return Err(err(if fee_budget_exhausted {
                    "BUDGET_EXHAUSTED"
                } else {
                    "INDEPENDENT_SIMULATION_UNAVAILABLE"
                }));
            }
            if let Some(preferred) = comparison.ranked.first() {
                preferred.apply(&selected, response, ordered.single.as_ref())?;
            } else {
                candidate_costs::publish_ordered_baseline(response, selected.context(), ordered.single.as_ref())?;
            }
            return Ok((None, None));
        };
        self.check_verified_view(selected.view(), selected.expires())?;
        let supports_shared = backend.has_shared_executor(true, true, true);
        if !ordered_execution_available && supports_shared
            && cost_backend.is_some() && backend.price_identity().is_some()
        {
            comparison = candidate_costs::disclose_shared_comparisons(
                &self.config,
                &backend,
                selected.clone(),
                state_policy::candidate_refinement_cutoff(deadline),
                response,
                Some(MAX_VERIFIED_SHARED_EXECUTIONS),
                false,
            ).await?;
        }
        let needs_gross_comparison = response["quality"]["costRanking"]["costAdjustmentApplied"] == false
            && (comparison.ranked.is_empty() || comparison.valuation_incomplete);
        let gross_fallback_slots = candidate_costs::gross_fallback_slots(
            MAX_VERIFIED_SHARED_EXECUTIONS, comparison.ranked.len(), !comparison.unpriced.is_empty(),
        );
        if supports_shared && (needs_gross_comparison || gross_fallback_slots > 0) {
            let candidate_backend = backend.clone();
            let candidate_basis = selected.clone();
            let config = self.config.clone();
            let cutoff = state_policy::candidate_refinement_cutoff(deadline);
            let rejected = comparison.rejected.clone();
            let unpriced = comparison.unpriced.clone();
            let priced: std::collections::BTreeSet<_> = comparison.ranked.iter()
                .filter_map(|candidate| candidate.candidate_hash().as_str().map(str::to_owned))
                .collect();
            let limit = if needs_gross_comparison {
                MAX_VERIFIED_SHARED_EXECUTIONS
            } else {
                gross_fallback_slots
            };
            let (bound, completed) = std::sync::mpsc::sync_channel(limit);
            let search = tokio::task::spawn_blocking(move || {
                candidate_costs::rank_gross_shared_executions(
                    &config, &candidate_backend, &candidate_basis, cutoff, limit,
                    |hash| !rejected.contains(hash)
                        && (needs_gross_comparison || unpriced.contains(hash) && !priced.contains(hash)),
                    |candidate| bound.try_send(candidate).is_ok(),
                )
            });
            let (ranked, gross) = candidate_costs::collect_gross_shared_executions(search, completed, cutoff).await?;
            comparison.refinement_deadline_hit |= gross.deadline_hit;
            comparison.gross_fallback_limit_hit |= gross.candidate_limit_hit;
            let comparable = ranked.len() + usize::from(gross.candidate_limit_hit);
            if needs_gross_comparison {
                comparison.ranked = ranked;
                comparison.comparable_count = comparable;
            } else {
                comparison.retain_gross_fallbacks(ranked, MAX_VERIFIED_SHARED_EXECUTIONS);
                comparison.comparable_count += comparable;
            }
        }
        if !ordered_execution_available && comparison.ranked.is_empty() && comparison.gross_fallback.is_empty() {
            let budget_hit = comparison.refinement_deadline_hit
                || response["quality"]["budgetExhausted"] == true
                || response["quality"]["optionalEvidenceDeadlineHit"] == true;
            return Err(err(if budget_hit { "BUDGET_EXHAUSTED" } else { "INDEPENDENT_SIMULATION_UNAVAILABLE" }));
        }
        if comparison.ranked.is_empty() && comparison.gross_fallback.is_empty()
            && ordered.is_empty() && !comparison.refinement_deadline_hit
        {
            let evidence = self
                .verify_execution(&backend, &selected, response, None, deadline)
                .await?;
            candidate_costs::publish_ordered_baseline(response, selected.context(), ordered.single.as_ref())?;
            return Ok((Some(evidence), None));
        }
        self.verify_ranked_executions(
            &backend, &selected, comparison, ordered, ordered_execution_available, response, deadline,
        )
            .await
            .map(|(evidence, replacement)| (Some(evidence), replacement))
    }

    /// Fix the execution context before any fee simulations. Every candidate
    /// and the final independent comparison use the same prepared backend.
    pub(super) async fn prepare_verified_backend(
        &self,
        verified_backend: Option<Arc<local_simulation::LocalSimulation>>,
        cost_backend: Option<&Arc<local_simulation::LocalSimulation>>,
        view: &QuoteView,
        wallets: [&str; 2],
        deadline: Instant,
    ) -> Result<Option<Arc<local_simulation::LocalSimulation>>> {
        let Some(backend) = verified_backend else {
            return Ok(None);
        };
        let _simulation = crate::quote_metrics::Stage::Simulation.start();
        let backend = cost_backend.cloned().unwrap_or(backend);
        let block = &view.reference.block;
        let chain = self.config.config.chains.iter()
            .find(|chain| chain.key == block.chain_key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let fork = &backend.fixture().execution_environment.fork;
        if !self.config.config.simulation.evm_fork_rpc_state(&chain.key, fork) {
            if !backend.matches_snapshot(&view.reference, &chain.genesis_hash) {
                return Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"));
            }
            return Ok(Some(backend));
        }
        if backend.fixture().state_anchor.chain_key != chain.key
            || backend.fixture().state_anchor.genesis_hash != chain.genesis_hash
        {
            return Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"));
        }
        let fixture =
            evm_receipt::refresh_simulation_fixture(self, backend.fixture(), block, wallets, deadline)
                .await
                .map_err(verification_error)?;
        let caller = wallets[0].to_owned();
        let prepared = tokio::task::spawn_blocking(move || backend.with_verified_fixture(fixture, &caller));
        let backend = tokio::time::timeout_at(deadline.into(), prepared)
            .await
            .map_err(|_| err("BUDGET_EXHAUSTED"))?
            .map_err(|_| err("SIMULATION_FAILED"))?
            .map_err(|_| err("SIMULATION_FAILED"))?;
        self.check_view(view)?;
        if self.replica.view(&block.chain_key)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(Some(backend))
    }

    async fn verify_ranked_executions(
        &self,
        backend: &Arc<local_simulation::LocalSimulation>,
        selected: &local_simulation::Selection,
        comparison: candidate_costs::SharedComparisonResult,
        ordered: OrderedComparison,
        ordered_execution_available: bool,
        response: &mut Value,
        deadline: Instant,
    ) -> Result<(Value, Option<local_simulation::Selection>)> {
        let preference = comparison.verification_candidates(
            &ordered,
            ordered_execution_available,
            matches!(selected, local_simulation::Selection::ExactOut(_)),
        );
        let candidate_limit_hit =
            comparison.comparable_count > comparison.ranked.len() + comparison.gross_fallback.len()
                || comparison.gross_fallback_limit_hit
                || ordered.limit_hit();
        let total_attempts = preference.len();
        let prioritized_attempts = preference.iter().position(VerificationCandidate::is_gross_fallback)
            .unwrap_or(total_attempts);
        let mut attempts = Vec::with_capacity(total_attempts);
        let mut deadline_hit = comparison.refinement_deadline_hit;
        let mut failure = None;
        let mut shared_failure: Option<String> = None;

        for (index, candidate) in preference.into_iter().enumerate() {
            let start = Instant::now();
            if start >= deadline {
                return Err(err("BUDGET_EXHAUSTED"));
            }
            let attempt_deadline = verification_attempt_deadline(
                start, deadline, index, prioritized_attempts, total_attempts,
            );
            let gross_fallback = candidate.is_gross_fallback();
            let shared = matches!(&candidate, VerificationCandidate::Shared(_) | VerificationCandidate::GrossFallback(_));
            let mut attempt = json!({"kind": if shared { "SHARED" } else { "ORDERED" }, "planHash": response["planHash"]});
            if gross_fallback {
                attempt["feeRankedFallback"] = true.into();
            }
            let (mut promoted, replacement, shared_replay) = match candidate {
                VerificationCandidate::Primary => (None, None, None),
                VerificationCandidate::Shared(candidate) | VerificationCandidate::GrossFallback(candidate) => {
                    let mut candidate_quote = response.clone();
                    if gross_fallback {
                        use_gross_verification_objective(&mut candidate_quote)?;
                    }
                    candidate.apply(selected, &mut candidate_quote, ordered.single.as_ref())?;
                    attempt["candidateHash"] = candidate.candidate_hash().clone();
                    (Some(candidate_quote), None, candidate.local_execution())
                }
                VerificationCandidate::Ordered(candidate) | VerificationCandidate::GrossOrdered(candidate) => {
                    let mut candidate_quote = response.clone();
                    if gross_fallback {
                        use_gross_verification_objective(&mut candidate_quote)?;
                    }
                    let replacement = candidate.promote(&mut candidate_quote, &self.config.config.routing.route_activation_cost)?;
                    attempt["planHash"] = candidate.plan_hash().into();
                    (Some(candidate_quote), Some(replacement), None)
                }
            };
            let trial = promoted.as_mut().unwrap_or(&mut *response);
            let execution = replacement.as_ref().unwrap_or(selected);
            match self
                .verify_execution(backend, execution, trial, shared_replay, attempt_deadline)
                .await
            {
                Ok(evidence) => {
                    if let Some(promoted) = promoted {
                        *response = promoted;
                    }
                    if !ordered_execution_available {
                        mark_shared_basis(&mut response["quality"])?;
                    }
                    if !shared {
                        candidate_costs::publish_ordered_baseline(
                            response, execution.context(), ordered.single.as_ref(),
                        )?;
                        if let Some(code) = shared_failure {
                            response["quality"]["costRanking"]["sharedVerificationFallback"] = code.into();
                        }
                    }
                    attempt["status"] = "VERIFIED".into();
                    attempts.push(attempt);
                    response["quality"]["verifiedExecutionSearch"] = json!({
                        "comparableSharedCandidates": comparison.comparable_count,
                        "unpricedSharedCandidates": comparison.unpriced.len(),
                        "comparableOrderedCandidates": ordered.comparable_count,
                        "pendingOrderedFallbackCandidates": ordered.pending_count,
                        "orderedExecutionAvailable": ordered_execution_available,
                        "orderingObjective": response["quality"]["costRanking"]["objective"],
                        "eligibleAttempts": total_attempts,
                        "prioritizedAttempts": prioritized_attempts,
                        "candidateLimitHit": candidate_limit_hit,
                        "deadlineHit": deadline_hit,
                        "attempts": attempts,
                    });
                    if deadline_hit || candidate_limit_hit {
                        response["quality"]["budgetExhausted"] = true.into();
                    }
                    return Ok((evidence, replacement));
                }
                Err(error) if retry_verified_execution(&error.0) => {
                    deadline_hit |= error.0 == "BUDGET_EXHAUSTED";
                    if shared {
                        shared_failure = Some(error.0.clone());
                    }
                    attempt["status"] = "REJECTED".into();
                    attempt["reason"] = error.0.clone().into();
                    attempts.push(attempt);
                    failure = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        if deadline_hit || candidate_limit_hit {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        Err(failure.unwrap_or_else(|| err("INDEPENDENT_SIMULATION_UNAVAILABLE")))
    }

    async fn verify_execution(
        &self,
        backend: &Arc<local_simulation::LocalSimulation>,
        selected: &local_simulation::Selection,
        quote: &mut Value,
        shared_replay: Option<&Value>,
        deadline: Instant,
    ) -> Result<Value> {
        let mut attempt = self.metrics.final_checks.begin_evm();
        let result = self.verify_execution_attempt(
            backend, selected, quote, shared_replay, deadline, &mut attempt,
        ).await;
        attempt.finish(result)
    }

    async fn verify_execution_attempt(
        &self,
        backend: &Arc<local_simulation::LocalSimulation>,
        selected: &local_simulation::Selection,
        quote: &mut Value,
        shared_replay: Option<&Value>,
        deadline: Instant,
        attempt: &mut crate::quote_metrics::FinalCheck<'_>,
    ) -> Result<Value> {
        self.check_verified_view(selected.view(), selected.expires())?;
        let execution_selection = quote["executionSelectionHash"].as_str();
        let ranking = &quote["quality"]["costRanking"];
        let choice = &ranking["executionSelection"];
        let chain = self
            .config
            .config
            .chains
            .iter()
            .find(|chain| chain.key == selected.context().chain_key)
            .ok_or_else(|| err("CHAIN_NOT_CONFIGURED"))?;
        let matches_fixture =
            backend.matches_snapshot(&selected.view().reference, &chain.genesis_hash);
        let reusable = |replay: &Value| {
            matches_fixture
                && replay_matches_worker(replay, quote, &backend.bundle_sha256, &backend.worker_sha256)
        };
        let replay = if let Some(selection_hash) = execution_selection {
            if choice["selectionHash"] != selection_hash {
                return Err(err("EXECUTION_SELECTION_HASH_MISMATCH"));
            }
            if choice["executionBlockHash"] != backend.fixture().execution_environment.block_hash {
                return Err(err("SNAPSHOT_REORGED"));
            }
            let shared = local_simulation::SharedCandidate::from_execution_selection(choice)?;
            let replay = if let Some(replay) = shared_replay.filter(|replay| {
                reusable(replay) && replay["bindingHash"] == choice["bindingHash"]
            }) {
                Cow::Borrowed(replay)
            } else {
                Cow::Owned(
                    backend
                        .clone()
                        .execute_shared(self.config.clone(), selected.clone(), deadline, shared, None)
                        .await
                        .inspect_err(|error| attempt.worker_error(&error.code))
                        .map_err(verification_error)?,
                )
            };
            candidate_costs::recheck_execution_selection(
                choice,
                &replay,
                selected.context(),
                matches!(selected, local_simulation::Selection::ExactOut(_)),
            ).map_err(|error| {
                if choice["scope"] == candidate_costs::SHARED_GROSS_SCOPE && error.0 == "EXECUTION_SELECTION_HASH_MISMATCH" {
                    // A locally proposed binding may settle differently. Try
                    // the next candidate within the original request budget.
                    err("SIMULATION_FAILED")
                } else {
                    error
                }
            })?;
            replay
        } else {
            let retained = &ranking["candidateExecutions"][selected.plan_hash()];
            let replay = if reusable(retained)
                && quote["planHash"] == selected.plan_hash()
                && backend
                    .candidate_binding(&self.config, selected)
                    .is_ok_and(|binding| retained["bindingHash"] == binding)
            {
                Cow::Borrowed(retained)
            } else {
                Cow::Owned(
                    backend
                        .clone()
                        .execute(self.config.clone(), selected.clone(), deadline)
                        .await
                        .inspect_err(|error| attempt.worker_error(&error.code))
                        .map_err(verification_error)?,
                )
            };
            candidate_costs::recheck_ordered_fee(quote, &replay, selected.context())?;
            replay
        };
        let reused_local_execution = matches!(replay, Cow::Borrowed(_));
        let native = evm_receipt::compare_simulation(
            self,
            backend.fixture(),
            selected.context(),
            &replay,
            None,
            deadline,
        )
        .await
        .inspect_err(|error| attempt.worker_error(&error.code))
        .map_err(verification_error)?;
        let verified_execution_block = &backend.fixture().execution_environment.block_hash;
        let env = &backend.fixture().execution_environment;
        let simulator = replay["outcome"]["simulator_version"].as_str();
        let supported_simulator = if simulator == Some(MIXED_V2_V3_SIMULATOR_VERSION) {
            execution_selection.is_none()
        } else if selected.uses_uniswap_v3() {
            execution_selection.is_none() && simulator == Some(V3_SWAP_SIMULATOR_VERSION)
        } else if execution_selection.is_some() || env.fork != "cancun" {
            simulator == env.atomic_v2_simulator_version()
        } else {
            simulator != Some(V3_SWAP_SIMULATOR_VERSION)
        };
        if !native["settlement"].is_object()
            || native["executionContextBlockHash"] != *verified_execution_block
            || native["settlement"]["actualInputConsumed"] != quote["consumedIn"]
            || native["settlement"]["actualBuyAmount"] != quote["grossBuyAmount"]
            || !supported_simulator
        {
            return Err(err("SIMULATION_FAILED"));
        }
        self.check_verified_view(selected.view(), selected.expires())?;
        let simulator_version = &replay["outcome"]["simulator_version"];
        let plan_hash = &quote["planHash"];
        let mut evidence = json!({
            "planHash":plan_hash,"snapshotRef":selected.view().reference,
            "requestHash":quote["requestHash"],"workerHash":replay["workerHash"],
            "bundleHash":replay["bundleHash"],"simulatorVersion":simulator_version,
            "transactionCommitment":transaction_commitment(&replay)?,
            "nodeSimulation":native,
        });
        if let Some(hash) = execution_selection {
            evidence["executionSelectionHash"] = hash.into();
        }
        if let Some(limits) = replay.get("routeLimits") {
            evidence["routeLimits"] = limits.clone();
        }
        let mut verification = json!({
            "level":"VERIFIED","success":true,"planHash":plan_hash,
            "executionContextBlockHash":verified_execution_block,
            "simulatorVersion":simulator_version,"evidenceId":hash(&evidence)?,
            "reusedLocalExecution":reused_local_execution,
        });
        if let Some(limits) = evidence.get("routeLimits") {
            verification["routeLimits"] = limits.clone();
        }
        if let Some(hash) = execution_selection {
            verification["executionSelectionHash"] = hash.into();
            if choice["scope"] == candidate_costs::SHARED_GROSS_SCOPE {
                super::cost_fallback::publish_verified_native_fee(quote, &native);
            }
        } else {
            super::cost_fallback::publish_verified_native_fee(quote, &native);
        }
        quote["verification"] = verification;
        Ok(evidence)
    }

    pub(super) async fn recheck_verified_quote(
        &self,
        evidence: Option<&Value>,
        view: &QuoteView,
        expires: u64,
        deadline: Instant,
    ) -> Result<()> {
        let _simulation = crate::quote_metrics::Stage::Simulation.start();
        self.check_verified_view(view, expires)?;
        let source = &view.reference.block;
        let evidence = evidence.ok_or_else(|| err("SIMULATION_FAILED"))?;
        let native = &evidence["nodeSimulation"];
        let execution_hash = native["executionContextBlockHash"]
            .as_str()
            .filter(|_| native["sourceBlockHash"] == source.hash)
            .ok_or_else(|| err("SIMULATION_FAILED"))?;
        let fork = native["executionFork"].as_str().unwrap_or("cancun");
        evm_receipt::recheck_simulation_context(self, source, execution_hash, fork, deadline)
            .await
            .map_err(verification_error)?;
        self.check_verified_view(view, expires)
    }

    fn check_verified_view(&self, view: &QuoteView, expires: u64) -> Result<()> {
        self.check_view(view)?;
        if self.replica.view(&view.reference.block.chain_key)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        if expires <= now_ms() {
            return Err(err("QUOTE_EXPIRED"));
        }
        Ok(())
    }
}

// Only reuse a completed local outcome within the request that produced it.
// The independent node still checks the same transaction at the pinned block.
fn replay_matches_worker(replay: &Value, quote: &Value, bundle: &str, worker: &str) -> bool {
    replay["bundleHash"] == bundle
        && replay["workerHash"] == worker
        && replay["quoteKind"] == quote["kind"]
        && replay["verification"]["success"] == true
        && replay["outcome"]["matches_plan"] == true
        && replay["outcome"]["execution"]["status"] == "SUCCESS"
        && replay["outcome"]["actual_input_consumed"] == quote["consumedIn"]
        && replay["outcome"]["actual_buy_amount"] == quote["grossBuyAmount"]
}

#[test]
fn local_replay_reuse_requires_the_worker_bundle_and_complete_settlement() {
    for kind in ["EXACT_IN", "EXACT_OUT"] {
        let quote = json!({"kind":kind,"consumedIn":"100","grossBuyAmount":"92"});
        let replay = json!({
            "bundleHash":"bundle","workerHash":"worker","quoteKind":kind,
            "verification":{"success":true},
            "outcome":{"matches_plan":true,"actual_input_consumed":"100","actual_buy_amount":"92",
                "execution":{"status":"SUCCESS"}},
        });
        assert!(replay_matches_worker(&replay, &quote, "bundle", "worker"));
        for (field, changed) in [
            ("/bundleHash", json!("other-bundle")),
            ("/workerHash", json!("other-worker")),
            ("/quoteKind", Value::Null),
            ("/verification/success", json!(false)),
            ("/outcome/matches_plan", json!(false)),
            ("/outcome/execution/status", json!("REVERT")),
            ("/outcome/actual_input_consumed", json!("99")),
            ("/outcome/actual_buy_amount", json!("91")),
        ] {
            let mut wrong = replay.clone();
            *wrong.pointer_mut(field).unwrap() = changed;
            assert!(
                !replay_matches_worker(&wrong, &quote, "bundle", "worker"),
                "{field}"
            );
        }
    }
}

fn transaction_commitment(replay: &Value) -> Result<String> {
    let transaction = replay.get("transaction").filter(|value| value.is_object())
        .ok_or_else(|| err("SIMULATION_FAILED"))?;
    hash(&(transaction, &replay["transactionContext"]))
}

pub(super) fn recheck_execution_evidence(
    quote: &Value,
    stored: &Value,
    replay: &Value,
    context: &xone_execution_plan::Context,
) -> Result<()> {
    let verification = &quote["verification"];
    if stored["planHash"] != quote["planHash"]
        || stored["requestHash"] != quote["requestHash"]
        || stored["snapshotRef"] != quote["snapshotRef"]
        || stored["nodeSimulation"] != replay["nodeSimulation"]
        || stored["nodeSimulation"]["bindingHash"] != replay["bindingHash"]
        || stored["bundleHash"] != replay["bundleHash"]
        || stored["workerHash"] != replay["workerHash"]
        || stored["executionSelectionHash"] != replay["executionSelectionHash"]
        || quote["executionSelectionHash"] != replay["executionSelectionHash"]
        || verification["executionSelectionHash"] != replay["executionSelectionHash"]
        || stored["routeLimits"] != replay["routeLimits"]
        || verification["routeLimits"] != replay["routeLimits"]
        || stored["transactionCommitment"] != transaction_commitment(replay)?
        || verification["evidenceId"] != hash(stored)?
    {
        return Err(err("SIMULATION_FAILED"));
    }
    if replay["executionSelectionHash"].is_null() {
        candidate_costs::recheck_ordered_fee(quote, replay, context)?;
    }
    Ok(())
}

#[test]
fn verified_replay_binds_transaction_context_and_limits() {
    let context = xone_execution_plan::Context {
        chain_key: "evm:1".into(), caller: "caller".into(), recipient: "recipient".into(),
        sell_token: "sell".into(), buy_token: "buy".into(), deadline_ms: 1000, slippage_bps: 10,
    };
    let replay = json!({
        "transaction":{"data":"0x01"},"transactionContext":{"gasLimit":200},
        "routeLimits":[{"minBuyAmount":"50"}],"nodeSimulation":{"bindingHash":"binding"},
        "bindingHash":"binding","bundleHash":"bundle","workerHash":"worker",
    });
    let stored = json!({
        "planHash":"plan","requestHash":"request","snapshotRef":{"block":"source"},
        "nodeSimulation":replay["nodeSimulation"],"bundleHash":replay["bundleHash"],
        "workerHash":replay["workerHash"],"routeLimits":replay["routeLimits"],
        "transactionCommitment":transaction_commitment(&replay).unwrap(),
    });
    let quote = json!({
        "kind":"EXACT_OUT","planHash":"plan","requestHash":"request","snapshotRef":stored["snapshotRef"],
        "verification":{"routeLimits":stored["routeLimits"],"evidenceId":hash(&stored).unwrap()},
    });
    assert!(recheck_execution_evidence(&quote, &stored, &replay, &context).is_ok());
    for (field, changed) in [
        ("transaction", json!({"data":"0x02"})),
        ("transactionContext", json!({"gasLimit":201})),
        ("routeLimits", json!([{"minBuyAmount":"49"}])),
        ("bindingHash", json!("other binding")),
    ] {
        let mut mismatched = replay.clone();
        mismatched[field] = changed;
        assert_eq!(
            recheck_execution_evidence(&quote, &stored, &mismatched, &context).unwrap_err().0,
            "SIMULATION_FAILED",
        );
    }
}

fn verification_attempt_deadline(
    start: Instant,
    deadline: Instant,
    index: usize,
    prioritized_attempts: usize,
    total_attempts: usize,
) -> Instant {
    // Reserve one share for the entire gross fallback group while ranked
    // attempts remain. Split the unused time among fallbacks on entry.
    let shares = if index < prioritized_attempts && prioritized_attempts < total_attempts {
        prioritized_attempts - index + 1
    } else {
        total_attempts - index
    };
    start + (deadline - start) / shares as u32
}

#[test]
fn ranked_verification_reserves_one_share_for_all_gross_fallbacks() {
    use std::time::Duration;

    let now = Instant::now();
    let end = now + Duration::from_millis(120);
    for total in [3, 4, 7] {
        let first = verification_attempt_deadline(now, end, 0, 2, total);
        assert_eq!(first - now, Duration::from_millis(40));
        let second = verification_attempt_deadline(first, end, 1, 2, total);
        assert_eq!(second - first, Duration::from_millis(40));
        let first_fallback = verification_attempt_deadline(second, end, 2, 2, total);
        assert_eq!(
            first_fallback - second,
            Duration::from_millis(40) / (total - 2) as u32,
        );
        assert_eq!(verification_attempt_deadline(second, end, total - 1, 2, total), end);
    }
    assert_eq!(verification_attempt_deadline(now, end, 0, 2, 2) - now, Duration::from_millis(60));
    assert_eq!(verification_attempt_deadline(now, end, 0, 0, 1), end);
}

fn use_gross_verification_objective(quote: &mut Value) -> Result<()> {
    let exact_out = quote["kind"] == "EXACT_OUT";
    let ranking = quote["quality"]["costRanking"].as_object_mut()
        .ok_or_else(|| err("CANDIDATE_COST_DISCLOSURE_BINDING"))?;
    let mut prior = serde_json::Map::new();
    for key in [
        "scope", "objective", "costAdjustmentApplied", "chainFeeCompleteness",
        "optimizer", "selectedExecution", "priceBookHash", "publicationRevision",
    ] {
        if let Some(value) = ranking.remove(key) {
            prior.insert(key.into(), value);
        }
    }
    ranking.insert("feeRankedPrimary".into(), prior.into());
    ranking.insert("costAdjustmentApplied".into(), false.into());
    ranking.insert("scope".into(), "GROSS_AFTER_FEE_RANKED_VERIFICATION_REJECTION".into());
    ranking.insert("chainFeeCompleteness".into(), "UNAVAILABLE".into());
    ranking.insert("objective".into(), if exact_out {
        "MINIMUM_REQUIRED_SELL_AMOUNT"
    } else {
        "MAXIMUM_GROSS_BUY_AMOUNT"
    }.into());
    Ok(())
}

#[test]
fn gross_verification_fallback_keeps_previous_fee_evidence_separate() {
    for (kind, objective) in [
        ("EXACT_IN", "MAXIMUM_GROSS_BUY_AMOUNT"),
        ("EXACT_OUT", "MINIMUM_REQUIRED_SELL_AMOUNT"),
    ] {
        let mut trial = json!({
            "kind":kind,
            "quality":{"costRanking":{
                "costAdjustmentApplied":true,
                "objective":"FEE_ADJUSTED",
                "optimizer":{"selected_cost_token_units":"42"},
                "selectedExecution":{"bindingHash":"old"},
                "priceBookHash":"book","publicationRevision":7,
                "simulationAttempts":3,
            }},
        });
        use_gross_verification_objective(&mut trial).unwrap();
        let ranking = &trial["quality"]["costRanking"];
        assert_eq!(ranking["objective"], objective);
        assert_eq!(ranking["costAdjustmentApplied"], false);
        assert_eq!(ranking["simulationAttempts"], 3);
        assert!(ranking["selectedExecution"].is_null());
        assert!(ranking["priceBookHash"].is_null() && ranking["publicationRevision"].is_null());
        assert_eq!(ranking["feeRankedPrimary"]["priceBookHash"], "book");
        assert_eq!(ranking["feeRankedPrimary"]["publicationRevision"], 7);
        assert_eq!(ranking["feeRankedPrimary"]["selectedExecution"]["bindingHash"], "old");
        assert_eq!(ranking["feeRankedPrimary"]["optimizer"]["selected_cost_token_units"], "42");
    }
}

fn retry_verified_execution(code: &str) -> bool {
    matches!(
        code,
        "INDEPENDENT_SIMULATION_UNAVAILABLE" | "SIMULATION_FAILED" | "BUDGET_EXHAUSTED"
    )
}

fn verification_error(failure: local_simulation::Failure) -> xone_domain::Error {
    err(match failure.code.as_str() {
        "SIMULATION_TIMEOUT" | "SIMULATION_DEADLINE" => "BUDGET_EXHAUSTED",
        "SIMULATION_BUSY" => "RATE_LIMITED",
        code @ ("NATIVE_VALUATION_QUOTE_PRICE_CHANGED" | "NATIVE_VALUATION_DURABLE_UNAVAILABLE") => code,
        "EVM_NODE_RECEIPT_REORGED" | "EVM_NODE_SIMULATION_REORGED" => "SNAPSHOT_REORGED",
        "EXECUTION_ADAPTER_UNSUPPORTED" | "EVM_NODE_SIMULATION_UNSUPPORTED" => {
            "INDEPENDENT_SIMULATION_UNAVAILABLE"
        }
        _ => "SIMULATION_FAILED",
    })
}
