//! Optional local execution-cost ranking. Every cost is bound to its own plan;
//! local state and configured oracle authorization confer no production trust.
use crate::{
    exact_out::ExactOutCached,
    local_simulation::{LocalSimulation, Selection, SharedCandidate},
    shared_candidates::{Flow as SharedFlow, FLOWS},
    Cached,
};
use num_bigint::BigInt;
use serde_json::{json, Value};
use std::{
    cmp::Ordering as RankOrder,
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use xone_config::ConfigSnapshot;
use xone_domain::{err, Amount, Result};
use xone_execution_plan::{exact_out::ExactOutPlan, Context, Plan};
use xone_optimizer::cost_scoring::{fee_adjusted_objective, CandidateCost, CostRanking};
use xone_state_replica::QuoteView;

mod shared_baseline;
mod pruning;
pub(super) use pruning::{Pruning, FEE_PROBE_PLAN_DIVISOR, FEE_PROBE_TIME_DIVISOR};
mod solana_baseline;
#[cfg(test)]
mod busy_regression;
#[cfg(test)]
mod refresh_budget;
pub(super) use shared_baseline::{
    publish_ordered as publish_ordered_baseline, verify as verify_shared_baseline,
    verify_ordered as verify_ordered_baseline,
};

fn candidate_fee_cutoff(
    now: Instant,
    allocation_cutoff: Instant,
    multiple_allocations: bool,
) -> Instant {
    let remaining = allocation_cutoff.saturating_duration_since(now);
    if multiple_allocations {
        allocation_cutoff - remaining / 4
    } else {
        allocation_cutoff
    }
}

fn fee_attempt_deadline(
    now: Instant,
    cutoff: Instant,
    timeout: Duration,
    has_alternative: bool,
) -> Instant {
    let remaining = cutoff.saturating_duration_since(now);
    let allowance = if has_alternative {
        remaining / 2
    } else {
        remaining
    };
    cutoff.min(now + allowance.min(timeout))
}
#[derive(Default)]
struct OpFeeReserves {
    attempts: usize,
    exhausted: bool,
    unavailable: BTreeMap<String, usize>,
    by_plan: BTreeMap<String, Value>,
}

pub(super) const SHARED_FEE_RESERVE_DIVISOR: usize = 3;
pub(super) const MIN_ORDINARY_FEE_PLANS: usize = 2;
pub(super) const MAX_VERIFIED_ORDERED_FALLBACKS: usize = 2;
pub(super) const SHARED_GROSS_SCOPE: &str = "GROSS_AMOUNTS";
const ARBITRUM_RANKING: &str = "LOCAL_EVM_TRANSACTION_WITH_ARBITRUM_L1_ESTIMATE";
pub(super) const ARBITRUM_UNAVAILABLE: &str = "ARBITRUM_L1_ESTIMATE_UNAVAILABLE";

fn missing_arbitrum_fee(response: &Value) -> bool {
    response["transaction"]["chain_key"] == "evm:42161"
        && response["verification"]["success"] == true
        && response["costs"]["chainFeeCompleteness"] != crate::arbitrum_fee::SCOPE
}

fn arbitrum_completeness(execution: &Value) -> &'static str {
    if execution["costs"]["chainFeeCompleteness"] == crate::arbitrum_fee::SCOPE {
        crate::arbitrum_fee::SCOPE
    } else {
        "UNAVAILABLE"
    }
}

pub(super) fn fee_claim(ranking: &Value, off_grid: bool) -> &'static str {
    match (ranking["chainFeeCompleteness"] == crate::arbitrum_fee::SCOPE, off_grid) {
        (true, true) => "ARBITRUM_ESTIMATED_FEE_OBJECTIVE_WITHIN_EVALUATED_ALLOCATIONS",
        (true, false) => "ARBITRUM_ESTIMATED_FEE_OBJECTIVE_WITHIN_EVALUATED_ORDERED_GRID",
        (false, true) => "LOCAL_EXECUTION_FEE_OBJECTIVE_WITHIN_EVALUATED_ALLOCATIONS",
        (false, false) => "LOCAL_EXECUTION_FEE_OBJECTIVE_WITHIN_EVALUATED_ORDERED_GRID",
    }
}

#[derive(Default)]
struct OrdinaryFeeBounds {
    best: Option<BigInt>,
    best_single: Option<BigInt>,
}

impl OrdinaryFeeBounds {
    fn improves(score: &BigInt, incumbent: &BigInt, exact_out: bool) -> bool {
        if exact_out {
            score < incumbent
        } else {
            score > incumbent
        }
    }

    fn record(&mut self, amount: &Amount, fee: &Amount, exact_out: bool, single: bool) {
        let score = fee_adjusted_objective(amount, fee, exact_out);
        if single
            && self.best_single.as_ref().is_none_or(|old| Self::improves(&score, old, exact_out))
        {
            self.best_single = Some(score.clone());
        }
        if self.best.as_ref().is_none_or(|old| Self::improves(&score, old, exact_out)) {
            self.best = Some(score);
        }
    }

    fn dominates(&self, amount: &Amount, exact_out: bool, single: bool) -> bool {
        // Keep the independently priced single-route baseline even if a
        // split has already improved the overall economic objective.
        let incumbent = if single { &self.best_single } else { &self.best };
        incumbent.as_ref().is_some_and(|old| {
            let optimistic = fee_adjusted_objective(amount, &Amount::zero(), exact_out);
            Self::improves(old, &optimistic, exact_out)
        })
    }
}

#[test]
fn zero_fee_bounds_preserve_exact_amount_ties_and_the_single_route_baseline() {
    let amount = |value: u64| Amount::checked(value.into()).unwrap();
    let mut exact_in = OrdinaryFeeBounds::default();
    exact_in.record(&amount(120), &amount(3), false, false);
    assert!(exact_in.dominates(&amount(116), false, false));
    assert!(!exact_in.dominates(&amount(117), false, false));
    assert!(!exact_in.dominates(&amount(116), false, true));
    exact_in.record(&amount(115), &amount(4), false, true);
    assert!(exact_in.dominates(&amount(110), false, true));
    assert!(!exact_in.dominates(&amount(111), false, true));

    let mut exact_out = OrdinaryFeeBounds::default();
    exact_out.record(&amount(90), &amount(5), true, false);
    assert!(exact_out.dominates(&amount(96), true, false));
    assert!(!exact_out.dominates(&amount(95), true, false));
    assert!(!exact_out.dominates(&amount(96), true, true));
    exact_out.record(&amount(100), &amount(3), true, true);
    assert!(exact_out.dominates(&amount(104), true, true));
    assert!(!exact_out.dominates(&amount(103), true, true));
}

// Only counters survive a view change. In particular, a retry must construct
// fresh plan bindings, simulation evidence and OP templates.
#[derive(Default)]
pub(super) struct FeeAttempts {
    simulations: AtomicUsize,
    op_templates: AtomicUsize,
}

impl FeeAttempts {
    pub(super) fn snapshot(&self) -> (usize, usize) {
        (self.simulations.load(Ordering::Relaxed), self.op_templates.load(Ordering::Relaxed))
    }

    fn claim(counter: &AtomicUsize, limit: usize) -> bool {
        counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            (used < limit).then(|| used + 1)
        }).is_ok()
    }

    fn claim_simulation(&self, limit: usize) -> bool {
        Self::claim(&self.simulations, limit)
    }

    fn claim_op_template(&self, limit: usize) -> bool {
        Self::claim(&self.op_templates, limit)
    }
}

pub(crate) struct Model {
    config: Arc<ConfigSnapshot>,
    backend: Option<Arc<LocalSimulation>>,
    solana_api: Option<crate::Api>,
    solana_price: Option<Result<crate::solana_valuation::QuotePrice>>,
    max_plans: usize,
    request_attempts: Arc<FeeAttempts>,
    previous_attempts: usize,
    shared_plan_reserve: usize,
    shared_candidates_available: bool,
    ordinary_fee_cutoff_reason: Option<&'static str>,
    view: Arc<QuoteView>,
    runtime: tokio::runtime::Handle,
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    fee_cutoff: Instant,
    multiple_allocations: bool,
    attempt_deadline_hits: usize,
    attempts: usize,
    unavailable: BTreeMap<String, usize>,
    evidence: BTreeMap<String, Value>,
    assessed_plans: BTreeMap<String, CandidateCost>,
    // Search-time observations only become optimizer candidates after the
    // normal allocation replay has reproduced the very same plan hash.
    pruning_fees: BTreeMap<String, (Amount, Value)>,
    retain_ordered: bool,
    require_solana_execution: bool,
    ordered: OrderedComparison,
    gross_ordered: OrderedComparison,
    pending_ordered: OrderedComparison,
    ordinary_fee_bounds: Option<OrdinaryFeeBounds>,
    op_fee_reserves: Option<OpFeeReserves>,
}

pub(super) fn solana_enabled(config: &ConfigSnapshot, chain: &str) -> bool {
    chain.starts_with("solana:") && config.config.simulation.solana_candidate_cost_max_plans > 0
}

pub(super) fn fee_attempt_timeout_ms(simulation: &xone_config::Simulation, solana: bool) -> u64 {
    if solana {
        simulation.timeout_ms
    } else {
        simulation.timeout_ms.min(60_000)
    }
}

impl Model {
    pub(crate) fn new(
        api: &crate::Api,
        backend: Option<Arc<LocalSimulation>>,
        view: Arc<QuoteView>,
        cancelled: Arc<AtomicBool>,
        deadline: Instant,
        verified_quote: bool,
    ) -> Self {
        let simulation = &api.config.config.simulation;
        let solana = solana_enabled(&api.config, &view.reference.block.chain_key);
        let max_plans = if solana {
            simulation.solana_candidate_cost_max_plans
        } else {
            simulation.candidate_cost_max_plans
        };
        let op_fee_reserves = backend
            .as_ref()
            .filter(|backend| backend.has_op_source())
            .map(|_| OpFeeReserves::default());
        // Capture the request here, before moving this model to the blocking worker.
        let request_attempts = crate::state_policy::quote_fee_attempts().unwrap_or_default();
        let (simulations, templates) = request_attempts.snapshot();
        Self {
            config: api.config.clone(),
            backend,
            solana_api: solana.then(|| api.clone()),
            solana_price: None,
            max_plans,
            request_attempts,
            previous_attempts: if op_fee_reserves.is_some() { templates } else { simulations },
            shared_plan_reserve: 0,
            shared_candidates_available: false,
            ordinary_fee_cutoff_reason: None,
            view,
            runtime: tokio::runtime::Handle::current(),
            cancelled,
            deadline,
            fee_cutoff: deadline,
            multiple_allocations: false,
            attempt_deadline_hits: 0,
            attempts: 0,
            unavailable: BTreeMap::new(),
            evidence: BTreeMap::new(),
            assessed_plans: BTreeMap::new(),
            pruning_fees: BTreeMap::new(),
            retain_ordered: verified_quote && !solana,
            require_solana_execution: verified_quote && solana,
            ordered: OrderedComparison::default(),
            gross_ordered: OrderedComparison::default(),
            pending_ordered: OrderedComparison::default(),
            ordinary_fee_bounds: (!verified_quote).then(OrdinaryFeeBounds::default),
            op_fee_reserves,
        }
    }
    fn missing(&mut self, reason: &str) -> Result<CandidateCost> {
        *self.unavailable.entry(reason.into()).or_default() += 1;
        Ok(CandidateCost::Unavailable)
    }
    fn budget_exhausted(&mut self, reason: &'static str) -> Result<CandidateCost> {
        *self.unavailable.entry(reason.into()).or_default() += 1;
        self.ordinary_fee_cutoff_reason = Some(reason);
        Ok(if self.shared_candidates_available {
            CandidateCost::SharedBasisAfterFeeBudget
        } else {
            CandidateCost::BudgetExhausted
        })
    }
    pub(crate) fn set_allocation_cutoff(
        &mut self,
        until: Instant,
        path_count: usize,
        max_evaluations: usize,
    ) {
        self.multiple_allocations = path_count > 1 && max_evaluations > 1;
        self.fee_cutoff = candidate_fee_cutoff(
            Instant::now(),
            until.min(self.deadline),
            self.multiple_allocations,
        );
    }

    pub(crate) fn reserve_shared_attempts<'a>(
        &mut self,
        paths: impl IntoIterator<Item = &'a [xone_routing::Edge]>,
        max_splits: usize,
    ) {
        if max_splits < 2 || self.op_fee_reserves.is_some() {
            return;
        }
        let Some(backend) = self.backend.as_ref().filter(|backend| {
            backend.fixture().state_anchor.chain_key == self.view.reference.block.chain_key
        }) else {
            return;
        };
        let mut first_edges = std::collections::BTreeSet::new();
        let mut last_edges = std::collections::BTreeSet::new();
        let mut all_edges = std::collections::BTreeSet::new();
        for path in paths {
            if path.is_empty()
                || path.iter().any(|edge| edge.protocol != xone_domain::v2_swap::PROFILE)
            {
                continue;
            }
            let prefix = path.len() > 1
                && !first_edges.insert((path[0].pool_id.as_str(), path[0].zero_for_one));
            let last = &path[path.len() - 1];
            let suffix = path.len() > 1
                && !last_edges.insert((last.pool_id.as_str(), last.zero_for_one));
            let dag = path
                .iter()
                .any(|edge| !all_edges.insert((edge.pool_id.as_str(), edge.zero_for_one)));
            if backend.has_shared_executor(prefix, suffix, dag) {
                self.shared_candidates_available = true;
                let limit = self.plan_limit();
                if limit >= SHARED_FEE_RESERVE_DIVISOR {
                    self.shared_plan_reserve = limit.div_ceil(SHARED_FEE_RESERVE_DIVISOR)
                        .min(limit - MIN_ORDINARY_FEE_PLANS)
                        .min(xone_optimizer::MAX_SPLIT_REFINEMENT_STARTS);
                }
                return;
            }
        }
    }

    fn plan_limit(&self) -> usize {
        self.max_plans.saturating_sub(self.previous_attempts)
    }

    pub(crate) fn ordinary_plan_budget(&self) -> usize {
        self.plan_limit().saturating_sub(self.shared_plan_reserve)
    }

    pub(crate) fn can_prioritize_exact_out_input(&self, evaluations: usize) -> bool {
        self.ordinary_fee_bounds.is_some()
            && self.shared_candidates_available
            && self.unavailable.is_empty()
            && self.ordinary_plan_budget().saturating_sub(self.attempts) >= evaluations
            && Instant::now() < self.fee_cutoff
    }

    fn charge_execution(&mut self) -> bool {
        if !self.request_attempts.claim_simulation(self.max_plans) {
            return false;
        }
        self.attempts += 1;
        true
    }

    fn next_fee_deadline(&self, attempts_before: usize) -> Instant {
        fee_attempt_deadline(
            Instant::now(),
            self.fee_cutoff,
            Duration::from_millis(fee_attempt_timeout_ms(
                &self.config.config.simulation,
                self.solana_api.is_some(),
            )),
            self.multiple_allocations
                && self.ordinary_plan_budget().saturating_sub(attempts_before) > 1,
        )
    }

    fn worker_failure(
        &mut self,
        failure: xone_domain::Error,
        cutoff: Instant,
    ) -> Result<CandidateCost> {
        let busy_reason = if self.solana_api.is_some() {
            "SBF_SIMULATION_BUSY"
        } else {
            "SIMULATION_BUSY"
        };
        match failure.0.as_str() {
            "SIMULATION_TIMEOUT"
            | "SIMULATION_DEADLINE"
            | "SBF_SIMULATION_TIMEOUT"
            | "PREPARATION_RPC_TIMEOUT"
            | "BUDGET_EXHAUSTED"
                if Instant::now() >= cutoff =>
            {
                self.attempt_deadline_hits += 1;
                if cutoff == self.fee_cutoff {
                    self.budget_exhausted("SIMULATION_DEADLINE_EXHAUSTED")
                } else {
                    *self
                        .unavailable
                        .entry("SIMULATION_ATTEMPT_DEADLINE".into())
                        .or_default() += 1;
                    Ok(CandidateCost::Interrupted)
                }
            }
            // A timed-out job may still hold the worker permit during cleanup.
            // An admission failure ends FAST pricing for this worker. A
            // genuinely unpriced plan still needs raw ranking.
            code if code == busy_reason
                && self.ordinary_fee_bounds.as_ref().is_some_and(|b| b.best.is_some())
                && self.unavailable.keys().all(|code| code == "SIMULATION_ATTEMPT_DEADLINE") =>
            {
                self.budget_exhausted(busy_reason)
            }
            code if executor_outside_scope(code) || retryable_worker_absence(code) => {
                self.missing(code)
            }
            "SIMULATION_OBSERVATION_UNAVAILABLE" => self.missing(&failure.0),
            _ => Err(failure),
        }
    }

    fn check_request(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(err("CANCELLED"));
        }
        if Instant::now() >= self.deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        if !self.view.is_valid() {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    }
    pub(crate) fn exact_in(&mut self, plan: Plan) -> Result<CandidateCost> {
        let expected_in = plan.allocation.sell_amount.clone();
        let expected_out = plan.allocation.gross_buy_amount.clone();
        let selection = ordered_exact_in(self.view.clone(), plan);
        self.evaluate(selection, &expected_in, &expected_out, false)
    }
    pub(crate) fn exact_out(&mut self, plan: ExactOutPlan) -> Result<CandidateCost> {
        let expected_in = plan.allocation.required_input.clone();
        let expected_out = plan.allocation.gross_output().clone();
        let selection = ordered_exact_out(self.view.clone(), plan);
        self.evaluate(selection, &expected_in, &expected_out, true)
    }
    fn evaluate(
        &mut self,
        selection: Selection,
        input: &Amount,
        output: &Amount,
        exact_out: bool,
    ) -> Result<CandidateCost> {
        self.check_request()?;
        let (plan_hash, single) = match &selection {
            Selection::ExactIn(c) => (&c.plan.plan_hash, c.plan.allocation.routes.len() == 1),
            Selection::ExactOut(c) => (&c.plan.plan_hash, c.plan.allocation.routes.len() == 1),
        };
        if let Some(assessment) = self.assessed_plans.get(plan_hash) {
            return Ok(assessment.clone());
        }
        if self.solana_api.is_some() && !crate::preparation::admits_priced_solana_swap_packet(
            &selection, self.config.config.simulation.solana_compute_unit_price_micro_lamports,
        )? {
            self.assessed_plans
                .insert(plan_hash.clone(), CandidateCost::ExecutionRejected);
            return Ok(CandidateCost::ExecutionRejected);
        }
        let amount = if exact_out { input } else { output };
        let retain_pending = self.retain_ordered && self.op_fee_reserves.is_none();
        if self.unavailable.is_empty()
            && self.ordinary_fee_bounds.as_ref().is_some_and(|bounds| {
                bounds.dominates(amount, exact_out, single)
            })
        {
            // Skip pricing. The fee bound assumes the incumbent can execute,
            // so keep a bounded fallback for independent verification.
            if retain_pending {
                self.assessed_plans
                    .insert(plan_hash.clone(), CandidateCost::ZeroFeeBoundDominated);
                self.retain_gross_ordered(
                    Arc::new(selection),
                    SharedObjective::new(input.clone(), output.clone(), &Amount::zero(), exact_out),
                    exact_out,
                    true,
                );
            }
            return Ok(CandidateCost::ZeroFeeBoundDominated);
        }
        let shared_basis_after_fee_budget =
            self.ordinary_fee_cutoff_reason.is_some() && self.shared_candidates_available;
        if shared_basis_after_fee_budget && !retain_pending {
            return Ok(CandidateCost::SharedBasisAfterFeeBudget);
        }
        let plan_hash = plan_hash.clone();
        // FAST also needs the concrete plan behind a single-route fee score.
        // Do not spend a verification slot on it or rerun the simulation.
        let keep_single = single && self.backend.is_some() && self.solana_api.is_none();
        let alternate = (self.retain_ordered || keep_single).then(|| Arc::new(selection.clone()));
        let assessment = if let Some((fee, execution)) = self.pruning_fees.remove(&plan_hash) {
            self.evidence.insert(plan_hash.clone(), execution);
            CandidateCost::Priced(fee)
        } else if shared_basis_after_fee_budget {
            CandidateCost::SharedBasisAfterFeeBudget
        } else {
            self.evaluate_plan(selection, &plan_hash, input, output, exact_out)?
        };
        let assessment = if retain_pending
            && matches!(
                assessment,
                CandidateCost::Interrupted
                    | CandidateCost::BudgetExhausted
                    | CandidateCost::SharedBasisAfterFeeBudget
            )
        {
            CandidateCost::PendingIndependentVerification
        } else {
            assessment
        };
        let assessment = if self.require_solana_execution
            && matches!(assessment, CandidateCost::Unavailable)
            && !self.evidence.contains_key(&plan_hash)
        {
            CandidateCost::ExecutionUnverified
        } else {
            assessment
        };
        if let (Some(bounds), CandidateCost::Priced(fee)) =
            (&mut self.ordinary_fee_bounds, &assessment)
        {
            bounds.record(amount, fee, exact_out, single);
        }
        if let (true, Some(single), CandidateCost::Priced(fee)) = (keep_single, &alternate, &assessment) {
            let score = SharedObjective::new(input.clone(), output.clone(), fee, exact_out);
            if self.ordered.single.as_ref().is_none_or(|old| score.compare(&old.score, exact_out).is_gt()) {
                self.ordered.single = Some(PreferredOrdered {
                    selection: single.clone(), fee: Some(fee.clone()), score,
                });
            }
        }
        if let Some(selection) = alternate.filter(|_| self.retain_ordered) {
            if let CandidateCost::Priced(fee) = &assessment {
                self.ordered.consider(PreferredOrdered {
                    selection: selection.clone(),
                    fee: Some(fee.clone()),
                    score: SharedObjective::new(input.clone(), output.clone(), fee, exact_out),
                }, exact_out);
            }
            if matches!(
                assessment,
                CandidateCost::Priced(_)
                    | CandidateCost::Unavailable
                    | CandidateCost::PendingIndependentVerification
            ) {
                self.retain_gross_ordered(
                    selection,
                    SharedObjective::new(input.clone(), output.clone(), &Amount::zero(), exact_out),
                    exact_out,
                    matches!(assessment, CandidateCost::PendingIndependentVerification),
                );
            }
        }
        if !matches!(
            &assessment,
            CandidateCost::BudgetExhausted | CandidateCost::SharedBasisAfterFeeBudget | CandidateCost::Interrupted
        ) {
            // VERIFIED pending plans defer retries to independent verification.
            // Other per-attempt timeouts can be retried during fee evaluation.
            self.assessed_plans.insert(plan_hash, assessment.clone());
        }
        Ok(assessment)
    }

    fn retain_gross_ordered(
        &mut self,
        selection: Arc<Selection>,
        score: SharedObjective,
        exact_out: bool,
        pending: bool,
    ) {
        let candidate = PreferredOrdered { selection, fee: None, score };
        if pending {
            self.pending_ordered.consider(candidate.clone(), exact_out);
        }
        self.gross_ordered.consider(candidate, exact_out);
    }

    fn evaluate_plan(
        &mut self,
        selection: Selection,
        plan_hash: &str,
        input: &Amount,
        output: &Amount,
        exact_out: bool,
    ) -> Result<CandidateCost> {
        if Instant::now() >= self.fee_cutoff {
            return self.budget_exhausted("SIMULATION_DEADLINE_EXHAUSTED");
        }
        if let Some(api) = self.solana_api.clone() {
            return self.evaluate_solana(api, selection, plan_hash, input, output, exact_out);
        }
        let Some(backend) = self.backend.clone() else {
            return self.missing("LOCAL_BACKEND_UNAVAILABLE");
        };
        let genesis = &self
            .config
            .config
            .chains
            .iter()
            .find(|c| c.key == selection.context().chain_key)
            .ok_or_else(|| err("CHAIN_NOT_CONFIGURED"))?
            .genesis_hash;
        if !backend.matches_snapshot(&self.view.reference, genesis) {
            return self.missing("LOCAL_SOURCE_MISMATCH");
        }
        let template_deadline = self
            .op_fee_reserves
            .as_ref()
            .map(|reserves| self.next_fee_deadline(reserves.attempts));
        if let (Some(reserves), Some(template_deadline)) =
            (&mut self.op_fee_reserves, template_deadline)
        {
            if !reserves.by_plan.contains_key(plan_hash) {
                if !self.request_attempts.claim_op_template(self.max_plans) {
                    reserves.exhausted = true;
                } else {
                    reserves.attempts += 1;
                    match backend.op_template(&self.config, &selection, template_deadline, None) {
                        Ok(template) => {
                            reserves.by_plan.insert(
                                    plan_hash.to_owned(),
                                json!({"input":input,"output":output,
                                    "sourceAnchor":template["sourceAnchor"],
                                    "bundleHash":template["bundleHash"],
                                    "preSignatureFeeReserve":template["preSignatureFeeReserve"]}),
                            );
                        }
                        Err(failure) => *reserves.unavailable.entry(failure.code).or_default() += 1,
                    }
                }
            }
            self.check_request()?;
            if Instant::now() >= self.fee_cutoff {
                return self.budget_exhausted("SIMULATION_DEADLINE_EXHAUSTED");
            }
            return self.missing("OP_SIGNED_ENVELOPE_REQUIRED");
        }
        let binding = match backend.candidate_binding(&self.config, &selection) {
            Ok(binding) => binding,
            Err(e) if executor_outside_scope(&e.0) => return self.missing(&e.0),
            Err(e) => return Err(e),
        };
        if self.attempts >= self.ordinary_plan_budget() {
            return self.budget_exhausted("MAX_SIMULATION_PLANS");
        }
        let execution_deadline = self.next_fee_deadline(self.attempts);
        if Instant::now() >= self.fee_cutoff {
            return self.budget_exhausted("SIMULATION_DEADLINE_EXHAUSTED");
        }
        if !self.charge_execution() {
            return self.budget_exhausted("MAX_SIMULATION_PLANS");
        }
        let _simulation = crate::quote_metrics::Stage::Simulation.start();
        let context = selection.context().clone();
        let config = self.config.clone();
        let cancelled = self.cancelled.clone();
        let result = self.runtime.block_on(await_execution(
            async move {
                backend
                    .execute(config, selection, execution_deadline)
                    .await
                    .map_err(|e| err(&e.code))
            },
            cancelled,
        ));
        self.check_request()?;
        let response = match result {
            Ok(response) => response,
            Err(error) => return self.worker_failure(error, execution_deadline),
        };
        let assessment =
            assess_evm_execution(&response, &binding, &context, input, output, exact_out)?;
        if matches!(&assessment, CandidateCost::Unavailable) {
            let reason = if missing_arbitrum_fee(&response) {
                ARBITRUM_UNAVAILABLE
            } else {
                "EXECUTION_OR_AUTHORIZED_VALUATION_UNAVAILABLE"
            };
            *self
                .unavailable
                .entry(reason.into())
                .or_default() += 1;
        }
        self.evidence.insert(plan_hash.to_owned(), response);
        Ok(assessment)
    }

    fn evaluate_solana(
        &mut self,
        api: crate::Api,
        selection: Selection,
        plan_hash: &str,
        input: &Amount,
        output: &Amount,
        exact_out: bool,
    ) -> Result<CandidateCost> {
        let context = selection.context().clone();
        let token = cost_token(&context, exact_out);
        let needs_price = !solana_fee_uses_native_units(token);
        if self.attempts >= self.plan_limit() {
            return self.budget_exhausted("MAX_SIMULATION_PLANS");
        }
        let until = self.next_fee_deadline(self.attempts);
        if Instant::now() >= self.fee_cutoff {
            return self.budget_exhausted("SIMULATION_DEADLINE_EXHAUSTED");
        }
        if !self.charge_execution() {
            return self.budget_exhausted("MAX_SIMULATION_PLANS");
        }
        let _simulation = crate::quote_metrics::Stage::Simulation.start();
        let evidence = self.runtime.block_on(await_execution(
            async move {
                tokio::time::timeout_at(
                    until.into(),
                    crate::solana_simulation::candidate_execution(&api, &selection, until),
                )
                .await
                .map_err(|_| err("SIMULATION_TIMEOUT"))?
            },
            self.cancelled.clone(),
        ));
        self.check_request()?;
        let mut evidence = match evidence {
            Ok(value) => value,
            Err(failure) => match failure.0.as_str() {
                "PREPARATION_TRANSACTION_TOO_LARGE" | "SOLANA_PRIORITY_FEE_UNSUPPORTED" => {
                    return Ok(CandidateCost::ExecutionRejected);
                }
                "PREPARATION_RPC_TIMEOUT" if Instant::now() >= until => {
                    return self.worker_failure(failure, until);
                }
                "SOLANA_CANDIDATE_BANK_UNAVAILABLE"
                | "SOLANA_CANDIDATE_PREPARATION_UNAVAILABLE"
                | "SOLANA_CANDIDATE_FEE_BANK_MOVED"
                | "PREPARATION_SINGLE_POOL_ONLY"
                | "SBF_BANK_NOT_COVERED"
                // A candidate can touch accounts outside the proved bank
                // scope. Keep its indicative amount without a priced claim.
                | "SBF_VERSIONED_BANK_SCOPE_INCOMPLETE"
                | "SBF_VERSIONED_BANK_UNAVAILABLE"
                | "PREPARATION_RPC_TIMEOUT"
                | "PREPARATION_RPC_UNAVAILABLE"
                | "PREPARATION_STALE_RPC"
                | "PREPARATION_BLOCK_UNAVAILABLE"
                | "PREPARATION_BLOCKHASH_EXPIRED" => return self.missing(&failure.0),
                _ => return self.worker_failure(failure, until),
            },
        };
        if !evidence["rejection"].is_null() {
            if evidence["quoteViewId"] != self.view.view_id {
                return Err(err("SOLANA_CANDIDATE_REJECTION_BINDING"));
            }
            audited_solana_rejection(&evidence, &context, plan_hash, &self.view.reference)?;
            let rejection = &evidence["rejection"];
            if rejection["reason"] == "SBF_AMOUNT_MISMATCH"
                && rejection["observedInput"] == input.to_string()
                && rejection["observedOutput"] == output.to_string()
                && rejection["routeMismatch"] != true
            {
                return Err(err("SOLANA_CANDIDATE_REJECTION_BINDING"));
            }
            self.evidence.insert(plan_hash.to_owned(), evidence);
            return Ok(CandidateCost::ExecutionRejected);
        }
        if needs_price {
            let native = audited_solana_fee(
                &evidence,
                &context,
                plan_hash,
                input,
                output,
                exact_out,
                &self.view.reference,
            )?;
            if self.solana_price.is_none() {
                self.solana_price = Some(crate::solana_valuation::QuotePrice::load(
                    &self.config,
                    &self.view.reference.block,
                    token,
                    context.deadline_ms,
                ));
                self.check_request()?;
                if Instant::now() >= self.fee_cutoff {
                    // The execution and bank fee were already audited. Keep
                    // them with the raw candidate if valuation consumed the
                    // remaining fee budget. The next plan will hit the
                    // normal fee cutoff before any additional execution.
                    self.evidence.insert(plan_hash.to_owned(), evidence);
                    return self.missing("SIMULATION_DEADLINE_EXHAUSTED");
                }
            }
            if let Some(Err(error)) = self.solana_price.as_ref() {
                let reason = error.0.clone();
                self.evidence.insert(plan_hash.to_owned(), evidence);
                return self.missing(&reason);
            }
            let price = self
                .solana_price
                .as_ref()
                .and_then(|value| value.as_ref().ok())
                .ok_or_else(|| err("SOLANA_CANDIDATE_COST_VALUATION_BINDING"))?;
            evidence["tokenValuation"] = match price.fee_evidence(&native) {
                Ok(value) => value,
                Err(error) if error.0 == "AMOUNT_OVERFLOW" => {
                    self.evidence.insert(plan_hash.to_owned(), evidence);
                    return self.missing(&error.0);
                }
                Err(error) => return Err(error),
            };
            evidence
                .as_object_mut()
                .ok_or_else(|| err("SOLANA_CANDIDATE_COST_BINDING"))?
                .remove("bindingHash");
            evidence["bindingHash"] = xone_domain::hash(&evidence)?.into();
        }
        let fee = audited_solana_cost(
            &evidence,
            &context,
            plan_hash,
            input,
            output,
            exact_out,
            &self.view.reference,
        )?;
        self.evidence.insert(plan_hash.to_owned(), evidence);
        Ok(CandidateCost::Priced(fee))
    }

    pub(crate) fn finish(self, ranking: &CostRanking, selected_hash: &str) -> (Value, OrderedComparison) {
        let deadline_hit = self
            .unavailable
            .contains_key("SIMULATION_DEADLINE_EXHAUSTED");
        // Another request gets its full search allowance. Do not reuse
        // a ranking computed with a reduced allowance after a refresh.
        let retryable = self.previous_attempts > 0 || self
            .unavailable
            .keys()
            .any(|code| retryable_worker_absence(code));
        let mut value = json!({"version":"xone-local-candidate-execution-costs/1","scope":"LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY",
            "costAdjustmentApplied":ranking.cost_adjustment_applied,
            "objective":ranking.objective,"optimizer":ranking,
            "authority":"PROVIDED_LOCAL_STATE_AND_CONFIGURED_ORACLE_QUORUM",
            "chainFeeCompleteness":if self.evidence.is_empty() {"UNAVAILABLE"} else {"LOCAL_EVM_ONLY"},"completeQuoteCostRanking":false,
            "additionalOperationsIncluded":false,"productionVerified":false,
            "maxSimulationPlans":self.max_plans,
            "sharedSimulationPlansReserved":self.shared_plan_reserve,
            "sharedSearchContinuedAfterFeeBudget":self.ordinary_fee_cutoff_reason.is_some() && self.shared_candidates_available,
            "simulationAttempts":self.attempts,"simulationAttemptDeadlineHits":self.attempt_deadline_hits,
            "simulationBudgetExhausted":deadline_hit || self.attempt_deadline_hits > 0 || self.unavailable.contains_key("MAX_SIMULATION_PLANS"),
            "simulationDeadlineHit":deadline_hit,"simulationRetryable":retryable,"unavailableReasons":self.unavailable,
            "selectedPlanHash":selected_hash,"selectedExecution":self.evidence.get(selected_hash),
            "candidateExecutions":self.evidence});
        if matches!(
            self.ordinary_fee_cutoff_reason,
            Some("SIMULATION_BUSY" | "SBF_SIMULATION_BUSY")
        ) {
            value["simulationBudgetExhausted"] = true.into();
            value["simulationBusyCutoff"] = true.into();
        }
        if self.view.reference.block.chain_key == "evm:42161" {
            value["scope"] = ARBITRUM_RANKING.into();
            value["authority"] = "LOCAL_EVM_AND_CONFIGURED_NITRO_NODE_AND_ORACLE_QUORUM".into();
            value["chainFeeCompleteness"] = arbitrum_completeness(&value["selectedExecution"]).into();
        }
        if self.solana_api.is_some() {
            value["version"] = "xone-solana-candidate-execution-costs/1".into();
            value["scope"] = "SAME_FINALIZED_BANK_SOLANA_MESSAGE_NETWORK_FEE".into();
            value["authority"] = "OWNER_QUOTE_ACCOUNTS_AND_CAPTURED_SBF".into();
            value["quoteCachePolicy"] = "RESIMULATE_MESSAGE_AT_CURRENT_BANK".into();
            value["chainFeeCompleteness"] =
                if self.evidence.values().any(|e| e["feeAtoms"].is_string()) {
                    "PREPARED_MESSAGE_SBF_NETWORK_FEE"
                } else {
                    "UNAVAILABLE"
                }
                .into();
        }
        if let Some(reserves) = self.op_fee_reserves {
            // The unsigned OP template reports its deadline as SIMULATION_TIMEOUT.
            // Keep that result retryable even though ranking uses raw amounts.
            let deadline_hits = reserves
                .unavailable
                .get("SIMULATION_TIMEOUT")
                .copied()
                .unwrap_or_default();
            let budget_exhausted = reserves.exhausted || deadline_hits > 0;
            if budget_exhausted {
                value["simulationBudgetExhausted"] = true.into();
            }
            value["preSignatureFeeReserves"] = json!({
                "scope":"HISTORICAL_LOCAL_OP_UNSIGNED_CALL_TEMPLATES",
                "quoteViewId":self.view.view_id,
                "maxPlans":self.max_plans,
                "attemptedPlans":reserves.attempts,
                "attemptDeadlineHits":deadline_hits,
                "planLimitHit":reserves.exhausted,
                "budgetExhausted":budget_exhausted,
                "unavailableReasons":reserves.unavailable,
                "selected":reserves.by_plan.get(selected_hash),
                "byPlanHash":reserves.by_plan,
            });
        }
        if self.evidence.values().any(|e| {
            matches!(
                e["costs"]["scope"].as_str(),
                Some(
                    "DECLARED_LOCAL_APPROVAL_AND_SWAP"
                        | "DECLARED_LOCAL_WRAP_AND_SWAP"
                        | "DECLARED_LOCAL_WRAP_APPROVAL_AND_SWAP"
                )
            )
        }) {
            value["scope"] = "LOCAL_EVM_PLAN_NETWORK_FEES".into();
            value["additionalOperationsIncluded"] = true.into();
        }
        if let Some(Ok(price)) = self.solana_price.as_ref() {
            let (book, revision) = price.identity();
            value["priceBookHash"] = book.into();
            value["publicationRevision"] = revision.into();
        } else if let Some((book, revision)) =
            self.backend.as_ref().and_then(|b| b.price_identity())
        {
            value["priceBookHash"] = book.into();
            value["publicationRevision"] = revision.into();
        }
        let ordered = if !ranking.cost_adjustment_applied {
            self.gross_ordered.finish(selected_hash)
        } else if value["scope"] == "LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY"
            || value["scope"] == ARBITRUM_RANKING
        {
            self.ordered.finish(selected_hash).with_pending(self.pending_ordered)
        } else {
            OrderedComparison::default()
        };
        (value, ordered)
    }
}

pub(super) fn ordered_exact_in(view: Arc<QuoteView>, plan: Plan) -> Selection {
    Selection::ExactIn(Cached {
        view,
        expires: plan.context.deadline_ms,
        plan,
        response: Arc::new(Value::Null),
        request_hash: String::new(),
        refresh: None,
        simulation_evidence: None,
        shared_node_evidence: BTreeMap::new(),
        shared_op_evidence: BTreeMap::new(),
        shared_basis: BTreeMap::new(),
        quote_verification_evidence: None,
        evm_preparation: None,
    })
}

pub(super) fn ordered_exact_out(view: Arc<QuoteView>, plan: ExactOutPlan) -> Selection {
    Selection::ExactOut(ExactOutCached {
        view,
        expires: plan.context.deadline_ms,
        plan,
        response: Arc::new(Value::Null),
        request_hash: String::new(),
        refresh: None,
        simulation_evidence: None,
        shared_node_evidence: BTreeMap::new(),
        shared_op_evidence: BTreeMap::new(),
        shared_basis: BTreeMap::new(),
        quote_verification_evidence: None,
        evm_preparation: None,
    })
}

fn retryable_worker_absence(code: &str) -> bool {
    matches!(
        code,
        ARBITRUM_UNAVAILABLE
            | "SIMULATION_BUSY"
            | "SIMULATION_TIMEOUT"
            | "SIMULATION_DEADLINE"
            | "SIMULATION_ATTEMPT_DEADLINE"
            | "SIMULATION_WORKER_IO"
            | "SIMULATION_WORKER_SPAWN"
            | "SIMULATION_WORKER_EXIT"
            | "SBF_SIMULATION_BUSY"
            | "SBF_SIMULATION_TIMEOUT"
            | "SBF_WORKER_IO"
            | "SBF_WORKER_START_FAILED"
            | "SBF_WORKER_FAILED"
    )
}

fn executor_outside_scope(code: &str) -> bool {
    matches!(
        code,
        "EXECUTION_ADAPTER_UNSUPPORTED" | "EXECUTION_FACTORY_MISMATCH"
    )
}

async fn await_execution(
    execution: impl std::future::Future<Output = Result<Value>>,
    cancelled: Arc<AtomicBool>,
) -> Result<Value> {
    tokio::pin!(execution);
    loop {
        tokio::select! {
            result = &mut execution => return result,
            _ = tokio::time::sleep(Duration::from_millis(10)) => {
                if cancelled.load(Ordering::Acquire) { return Err(err("CANCELLED")); }
            }
        }
    }
}

pub(super) struct PreferredShared {
    score: SharedObjective,
    outranks_ordered: bool,
    choice: Value,
    execution: Value,
}

#[derive(Clone)]
pub(super) struct PreferredOrdered {
    selection: Arc<Selection>,
    fee: Option<Amount>,
    score: SharedObjective,
}

// Only ordered route allocations have a position on the search grid.
// Keep the primary plan's position with its comparison evidence on promotion.
fn replace_grid_position(
    quality: &mut serde_json::Map<String, Value>,
    primary: &mut serde_json::Map<String, Value>,
    replacement: Option<&Selection>,
) {
    let Some(search) = quality.get_mut("allocationSearch").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(previous) = search.remove("selectedOutsideGrid") else {
        return;
    };
    primary.insert("selectedOutsideGrid".into(), previous);
    let Some(selected) = replacement else {
        return;
    };
    let Some(parts) = search.get("gridParts").and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0) else {
        return;
    };
    let on_grid = match selected {
        Selection::ExactIn(c) => {
            let allocation = &c.plan.allocation;
            xone_optimizer::allocation_on_grid(
                &allocation.sell_amount, parts, allocation.routes.iter().map(|r| &r.amount_in),
            )
        }
        Selection::ExactOut(c) => {
            let allocation = &c.plan.allocation;
            xone_optimizer::allocation_on_grid(
                &allocation.target_output, parts, allocation.routes.iter().map(|r| r.output_target()),
            )
        }
    };
    search.insert("selectedOutsideGrid".into(), (!on_grid).into());
}

impl PreferredOrdered {
    pub(super) fn plan_hash(&self) -> &str {
        match self.selection.as_ref() {
            Selection::ExactIn(c) => &c.plan.plan_hash,
            Selection::ExactOut(c) => &c.plan.plan_hash,
        }
    }

    pub(super) fn promote(&self, quote: &mut Value, activation_cost: &Amount) -> Result<Selection> {
        let bad = || err("CANDIDATE_COST_DISCLOSURE_BINDING");
        let plan_hash = self.plan_hash();
        let mut primary = json!({"planHash": quote["planHash"], "consumedIn": quote["consumedIn"],
            "grossBuyAmount": quote["grossBuyAmount"], "minBuyAmount": quote["minBuyAmount"],
            "feeObjective": quote["costs"]["rankingObjective"]});
        let mut ranking = quote["quality"]["costRanking"].clone();
        ranking["selectedPlanHash"] = plan_hash.into();
        ranking["selectedExecution"] = ranking["candidateExecutions"][plan_hash].clone();
        if self.selection.context().chain_key == "evm:42161" {
            ranking["chainFeeCompleteness"] = arbitrum_completeness(&ranking["selectedExecution"]).into();
        }
        if let Some(fee) = &self.fee {
            ranking["optimizer"]["selected_cost_token_units"] = fee.to_string().into();
            ranking["optimizer"]["signed_objective_token_units"] = self.score.net.to_string().into();
            ranking["optimizer"].as_object_mut().ok_or_else(bad)?.remove("best_single_route");
        }
        let ranking_fields = ranking.as_object_mut().ok_or_else(bad)?;
        for field in ["sharedSuffixComparison", "sharedPrefixComparison", "sharedDagComparison", "sharedAlternativeComparisons"] {
            if let Some(value) = ranking_fields.remove(field) {
                primary["sharedFeeComparisons"][field] = value;
            }
        }

        let fields = quote.as_object_mut().ok_or_else(bad)?;
        fields.remove("routeSettlements");
        fields.remove("routeSettlementHash");
        match self.selection.as_ref() {
            Selection::ExactIn(c) => {
                let plan = &c.plan;
                let allocation = &plan.allocation;
                if let Some(settlements) = super::exact_in_settlements(allocation, &allocation.route_amounts)? {
                    quote["routeSettlementHash"] = super::exact_in_settlement_hash(plan_hash, &settlements)?.into();
                    quote["routeSettlements"] = settlements;
                }
                quote["minBuyAmount"] = json!(plan.min_buy_amount);
                quote["refund"] = json!(allocation.refund);
                quote["routes"] = json!(allocation.routes);
                quote["protocolViewIds"] = json!(c.view.protocol_bindings(allocation.routes.iter().flat_map(
                    |route| route.path.edges.iter().map(|edge| edge.pool_id.as_str()),
                ))?);
            }
            Selection::ExactOut(c) => {
                let plan = &c.plan;
                let allocation = &plan.allocation;
                let settlements = super::exact_out::route_settlements(allocation)?;
                quote["routeSettlementHash"] = super::exact_out::settlement_hash(plan_hash, &settlements)?.into();
                quote["routeSettlements"] = settlements;
                quote["minBuyAmount"] = json!(plan.min_buy_amount);
                quote["maxSellAmount"] = json!(plan.max_sell_amount);
                quote["requiredSellAmount"] = json!(allocation.required_input);
                quote["unusedInputBudget"] = json!(allocation.unused_input_budget);
                quote["outputSurplus"] = json!(Amount(&allocation.gross_output().0 - &allocation.target_output.0));
                quote["intermediateSurplus"] = json!(allocation.intermediate_surplus()?);
                quote["routes"] = json!(allocation.routes);
                for (protocol, scope) in super::exact_out::pair_path_policies(plan) {
                    quote["quality"]["pathPolicy"][protocol] = scope.into();
                }
                quote["protocolViewIds"] = json!(c.view.protocol_bindings(allocation.routes.iter().flat_map(
                    |route| route.edges.iter().map(|edge| edge.pool_id.as_str()),
                ))?);
            }
        }
        quote["planHash"] = plan_hash.into();
        quote["consumedIn"] = json!(self.score.input);
        quote["grossBuyAmount"] = json!(self.score.output);
        quote["costs"] = super::cost_fallback::costs(activation_cost);
        disclose(
            quote,
            &ranking,
            self.selection.context(),
            plan_hash,
            &self.score.input,
            &self.score.output,
        )?;
        let quality = quote["quality"].as_object_mut().ok_or_else(bad)?;
        for key in ["objectiveBound", "graphObjectiveBound", "singleRouteBaseline", "sharedSuffix", "sharedPrefix",
            "sharedDag", "sharedExecutionCandidates"] {
            if let Some(value) = quality.remove(key) {
                primary[key] = value;
            }
        }
        replace_grid_position(quality, primary.as_object_mut().ok_or_else(bad)?, Some(&self.selection));
        quality.insert("primaryOrderedPlan".into(), primary);
        quality.insert("costRanking".into(), ranking);
        quality.insert("optimalityClaim".into(), if self.fee.is_some() {
            "FEE_RANKED_INDEPENDENTLY_VERIFIED_CANDIDATES"
        } else {
            "GROSS_RANKED_INDEPENDENTLY_VERIFIED_CANDIDATES"
        }.into());
        let mut selection = self.selection.as_ref().clone();
        match &mut selection {
            Selection::ExactIn(c) => c.response = Arc::new(quote.clone()),
            Selection::ExactOut(c) => c.response = Arc::new(quote.clone()),
        }
        Ok(selection)
    }
}

#[derive(Default)]
pub(super) struct OrderedComparison {
    pub(super) single: Option<PreferredOrdered>,
    ranked: Vec<PreferredOrdered>,
    pub(super) comparable_count: usize,
    gross_fallback: Vec<PreferredOrdered>,
    pub(super) pending_count: usize,
}

impl OrderedComparison {
    fn consider(&mut self, candidate: PreferredOrdered, exact_out: bool) {
        self.comparable_count += 1;
        let index = self.ranked.partition_point(|old| !candidate.score.compare(&old.score, exact_out).is_gt());
        if index <= MAX_VERIFIED_ORDERED_FALLBACKS {
            self.ranked.insert(index, candidate);
            self.ranked.truncate(MAX_VERIFIED_ORDERED_FALLBACKS + 1);
        }
    }

    fn finish(mut self, selected_hash: &str) -> Self {
        self.ranked.retain(|candidate| candidate.plan_hash() != selected_hash);
        self.ranked.truncate(MAX_VERIFIED_ORDERED_FALLBACKS);
        self
    }

    fn with_pending(mut self, pending: Self) -> Self {
        self.pending_count = pending.comparable_count;
        self.gross_fallback = pending.ranked;
        retain_fee_and_gross_candidates(
            &mut self.ranked, &mut self.gross_fallback, MAX_VERIFIED_ORDERED_FALLBACKS,
        );
        self
    }

    pub(super) fn is_empty(&self) -> bool {
        self.ranked.is_empty() && self.gross_fallback.is_empty()
    }

    pub(super) fn limit_hit(&self) -> bool {
        self.comparable_count > self.ranked.len() + 1
            || self.pending_count > self.gross_fallback.len()
    }
}

pub(super) fn gross_fallback_slots(limit: usize, fee_ranked: usize, has_unpriced: bool) -> usize {
    if has_unpriced && limit > 0 {
        limit.saturating_sub(fee_ranked).max(1)
    } else {
        0
    }
}

fn retain_fee_and_gross_candidates<T>(fee_ranked: &mut Vec<T>, gross: &mut Vec<T>, limit: usize) {
    gross.truncate(gross_fallback_slots(limit, fee_ranked.len(), !gross.is_empty()));
    // Replace the lowest ranked fee candidate only once an actual gross
    // fallback is available for independent verification.
    fee_ranked.truncate(limit - gross.len());
}

pub(super) struct GrossOrderedCandidates<A> {
    ranked: Vec<(SharedObjective, A)>,
    comparable_count: usize,
}

impl<A: Clone> GrossOrderedCandidates<A> {
    pub(super) fn new() -> Self {
        Self { ranked: Vec::new(), comparable_count: 0 }
    }

    pub(super) fn consider(
        &mut self,
        allocation: &A,
        input: &Amount,
        output: &Amount,
        exact_out: bool,
        same_plan: impl Fn(&A) -> bool,
    ) {
        if self.ranked.iter().any(|(_, retained)| same_plan(retained)) {
            return;
        }
        self.comparable_count += 1;
        let score = SharedObjective::new(input.clone(), output.clone(), &Amount::zero(), exact_out);
        let index = self.ranked.partition_point(|(old, _)| !score.compare(old, exact_out).is_gt());
        if index <= MAX_VERIFIED_ORDERED_FALLBACKS {
            self.ranked.insert(index, (score, allocation.clone()));
            self.ranked.truncate(MAX_VERIFIED_ORDERED_FALLBACKS + 1);
        }
    }

    pub(super) fn finish(self, primary_hash: &str, mut build: impl FnMut(&A) -> Result<Selection>) -> Result<OrderedComparison> {
        let ranked = self.ranked.into_iter().map(|(score, allocation)| {
            Ok(PreferredOrdered { selection: Arc::new(build(&allocation)?), fee: None, score })
        }).collect::<Result<Vec<_>>>()?;
        Ok(OrderedComparison { ranked, comparable_count: self.comparable_count, ..Default::default() }.finish(primary_hash))
    }
}

pub(super) enum VerificationCandidate<'a> {
    Primary,
    Shared(&'a PreferredShared),
    Ordered(&'a PreferredOrdered),
    GrossFallback(&'a PreferredShared),
    GrossOrdered(&'a PreferredOrdered),
}

impl VerificationCandidate<'_> {
    pub(super) fn is_gross_fallback(&self) -> bool {
        matches!(self, Self::GrossFallback(_) | Self::GrossOrdered(_))
    }
}

impl PreferredShared {
    pub(super) fn candidate_hash(&self) -> &Value {
        &self.choice["candidateHash"]
    }

    pub(super) fn local_execution(&self) -> Option<&Value> {
        self.execution.is_object().then_some(&self.execution)
    }

    pub(super) fn apply(
        &self,
        selected: &Selection,
        quote: &mut Value,
        single: Option<&PreferredOrdered>,
    ) -> Result<()> {
        apply_shared_selection(
            selected,
            quote,
            &self.choice,
            &self.execution,
            matches!(selected, Selection::ExactOut(_)),
        )?;
        quote["quality"]["costRanking"]["executionSelection"] = self.choice.clone();
        shared_baseline::publish(quote, selected.context(), single)
    }
}

#[derive(Default)]
pub(super) struct SharedComparisonResult {
    pub(super) ranked: Vec<PreferredShared>,
    pub(super) comparable_count: usize,
    pub(super) refinement_deadline_hit: bool,
    pub(super) valuation_incomplete: bool,
    pub(super) rejected: BTreeSet<String>,
    pub(super) unpriced: BTreeSet<String>,
    pub(super) gross_fallback: Vec<PreferredShared>,
    pub(super) gross_fallback_limit_hit: bool,
}

impl SharedComparisonResult {
    pub(super) fn retain_gross_fallbacks(&mut self, gross: Vec<PreferredShared>, limit: usize) {
        self.gross_fallback = gross;
        retain_fee_and_gross_candidates(&mut self.ranked, &mut self.gross_fallback, limit);
    }

    /// `None` is the ordered allocation. Ties preserve its priority.
    pub(super) fn verification_preference(&self) -> Vec<Option<&PreferredShared>> {
        let ordered_rank = self.ranked.partition_point(|candidate| candidate.outranks_ordered);
        let mut preference: Vec<_> = self.ranked.iter().map(Some).collect();
        preference.insert(ordered_rank, None);
        preference
    }

    pub(super) fn verification_candidates<'a>(
        &'a self,
        ordered: &'a OrderedComparison,
        ordered_available: bool,
        exact_out: bool,
    ) -> Vec<VerificationCandidate<'a>> {
        if !ordered_available {
            return self.ranked.iter().map(VerificationCandidate::Shared)
                .chain(self.gross_fallback.iter().map(VerificationCandidate::GrossFallback))
                .collect();
        }
        let mut fallbacks = ordered.ranked.iter().peekable();
        let mut after_primary = false;
        let mut result = Vec::with_capacity(self.ranked.len() + ordered.ranked.len() + 1);
        for shared in self.verification_preference() {
            if let Some(shared) = shared {
                if after_primary {
                    while let Some(candidate) = fallbacks.next_if(|candidate| {
                        !shared.score.compare(&candidate.score, exact_out).is_gt()
                    }) {
                        result.push(VerificationCandidate::Ordered(candidate));
                    }
                }
                result.push(VerificationCandidate::Shared(shared));
            } else {
                result.push(VerificationCandidate::Primary);
                after_primary = true;
            }
        }
        result.extend(fallbacks.map(VerificationCandidate::Ordered));
        let mut gross_fallback: Vec<_> = ordered.gross_fallback.iter()
            .map(|candidate| (&candidate.score, VerificationCandidate::GrossOrdered(candidate)))
            .chain(self.gross_fallback.iter()
                .map(|candidate| (&candidate.score, VerificationCandidate::GrossFallback(candidate))))
            .collect();
        gross_fallback.sort_by(|(a, _), (b, _)| b.compare(a, exact_out));
        result.extend(gross_fallback.into_iter().map(|(_, candidate)| candidate));
        result
    }

    fn rank(&mut self, score: &SharedObjective, exact_out: bool) -> usize {
        self.comparable_count += 1;
        self.ranked
            .partition_point(|current| !score.compare(&current.score, exact_out).is_gt())
    }

    fn retain(&mut self, index: usize, limit: usize, candidate: PreferredShared) {
        self.ranked.insert(index, candidate);
        self.ranked.truncate(limit);
    }

    fn observe_fee_status(&mut self, candidate_hash: &str, status: &str, reason: Option<&str>) {
        let execution_unavailable = status.ends_with("_EXECUTION_UNAVAILABLE");
        if status == "SHARED_EXECUTION_REJECTED"
            || status.ends_with("_EXECUTOR_UNAVAILABLE")
            || (execution_unavailable && reason.is_some_and(shared_binding_outside_scope))
        {
            self.rejected.insert(candidate_hash.to_owned());
        } else if status.ends_with("_VALUATION_UNAVAILABLE")
            || matches!(status, "SIMULATION_BUDGET_EXHAUSTED" | "SIMULATION_DEADLINE_EXHAUSTED")
            || (execution_unavailable && reason.is_some_and(retryable_worker_absence))
        {
            self.unpriced.insert(candidate_hash.to_owned());
        }
        self.valuation_incomplete |= status.ends_with("_VALUATION_UNAVAILABLE");
    }
}

#[derive(Default)]
pub(super) struct GrossSharedSearch {
    pub(super) candidate_limit_hit: bool,
    pub(super) deadline_hit: bool,
}

pub(super) fn rank_gross_shared_executions(
    config: &ConfigSnapshot,
    backend: &LocalSimulation,
    selected: &Selection,
    deadline: Instant,
    limit: usize,
    eligible: impl Fn(&str) -> bool,
    mut retain: impl FnMut(PreferredShared) -> bool,
) -> Result<GrossSharedSearch> {
    let quote = selected.response();
    let exact_out = matches!(selected, Selection::ExactOut(_));
    let ordered = match selected {
        Selection::ExactIn(c) => (&c.plan.allocation.sell_amount, &c.plan.allocation.gross_buy_amount),
        Selection::ExactOut(c) => (&c.plan.allocation.required_input, c.plan.allocation.gross_output()),
    };
    let ordered_score = SharedObjective::new(ordered.0.clone(), ordered.1.clone(), &Amount::zero(), exact_out);
    let flows = shared_fee_order(&quote["quality"], exact_out, |flow| !backend.has_op_source() && backend.supports_shared_scope(selected, flow))?;
    let mut result = GrossSharedSearch::default();
    let mut retained = 0;
    for candidate in flows.into_iter().filter(|candidate| candidate.supported) {
        if Instant::now() >= deadline {
            result.deadline_hit = true;
            break;
        }
        let evidence = candidate.evidence;
        let bad = || err("CANDIDATE_COST_DISCLOSURE_BINDING");
        let candidate_hash = evidence["candidateHash"].as_str().ok_or_else(bad)?;
        if !eligible(candidate_hash) {
            continue;
        }
        let binding = match shared_binding(config, backend, selected, candidate.flow, candidate_hash) {
            Ok(Some(binding)) => binding,
            Ok(None) => continue,
            Err(error) if shared_binding_outside_scope(&error.0) => continue,
            Err(error) => return Err(error),
        };
        if Instant::now() >= deadline {
            result.deadline_hit = true;
            break;
        }
        if binding.input != candidate.optimistic.input || binding.output != candidate.optimistic.output {
            return Err(bad());
        }
        let score = candidate.optimistic;
        // The zero-fee amounts are the ranking basis, so the remaining
        // candidates cannot beat a full shortlist in this order. Deliver
        // each bound result before starting the next binding.
        if retained >= limit {
            result.candidate_limit_hit = true;
            break;
        }
        let outranks_ordered = score.compare(&ordered_score, exact_out).is_gt();
        let mut choice = json!({
            "kind":shared_kind(candidate.flow), "basisPlanHash":quote["planHash"],
            "sharedBasisPlanHash":evidence["basisPlanHash"], "candidateHash":candidate_hash,
            "bindingHash":binding.hash, "input":binding.input, "output":binding.output,
            "objectiveAtoms":score.net.to_string(), "maxSellAmount":binding.max_sell,
            "minBuyAmount":binding.min_buy, "executionBlockHash":backend.fixture().execution_environment.block_hash,
            "scope":SHARED_GROSS_SCOPE, "steps":evidence["candidate"]["steps"],
        });
        choice["selectionHash"] = xone_domain::hash(&choice)?.into();
        if Instant::now() >= deadline {
            result.deadline_hit = true;
            break;
        }
        if !retain(PreferredShared { score, outranks_ordered, choice, execution: Value::Null }) {
            break;
        }
        retained += 1;
    }
    Ok(result)
}

pub(super) async fn collect_gross_shared_executions(
    mut search: tokio::task::JoinHandle<Result<GrossSharedSearch>>,
    completed: std::sync::mpsc::Receiver<PreferredShared>,
    cutoff: Instant,
) -> Result<(Vec<PreferredShared>, GrossSharedSearch)> {
    let status = match tokio::time::timeout_at(cutoff.into(), &mut search).await {
        Ok(result) => result.map_err(|_| err("COMPUTE_TASK_FAILED"))??,
        Err(_) => {
            search.abort();
            GrossSharedSearch { deadline_hit: true, ..Default::default() }
        }
    };
    Ok((completed.try_iter().collect(), status))
}

#[tokio::test]
async fn slow_gross_binding_keeps_the_completed_verification_shortlist() {
    let (sender, completed) = std::sync::mpsc::sync_channel(2);
    for (id, output) in [("highest", "120"), ("next", "110")] {
        assert!(sender.try_send(PreferredShared {
            score: SharedObjective::new("100".parse().unwrap(), output.parse().unwrap(), &Amount::zero(), false),
            outranks_ordered: true,
            choice: json!({"candidateHash": id}),
            execution: Value::Null,
        }).is_ok());
    }
    let slow_binding = tokio::spawn(std::future::pending::<Result<GrossSharedSearch>>());
    let (ranked, status) = collect_gross_shared_executions(slow_binding, completed, Instant::now())
        .await.unwrap();
    assert!(status.deadline_hit);
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].candidate_hash(), "highest");
    assert_eq!(ranked[1].candidate_hash(), "next");
    assert!(matches!(sender.try_send(ranked.into_iter().next().unwrap()),
        Err(std::sync::mpsc::TrySendError::Disconnected(_))));
}

pub(super) async fn disclose_shared_comparisons(
    config: &Arc<ConfigSnapshot>,
    backend: &Arc<LocalSimulation>,
    selected: Selection,
    deadline: Instant,
    response: &mut Value,
    verified_limit: Option<usize>,
    ordered_available: bool,
) -> Result<SharedComparisonResult> {
    let mut additional_attempts = 0;
    let exact_out = matches!(selected, Selection::ExactOut(_));
    let ordered_fees_complete =
        selected.response()["quality"]["costRanking"]["costAdjustmentApplied"] == true;
    let retain_limit = verified_limit.unwrap_or(1);
    let mut result = SharedComparisonResult::default();
    let flows = shared_fee_order(&selected.response()["quality"], exact_out, |flow| {
        !backend.has_op_source() && backend.supports_shared_scope(&selected, flow)
    })?;
    let mut alternative_comparisons = Vec::new();
    let mut shared_attempt_deadline_hits = 0;
    let mut pending = None;
    let mut staged = None;
    for (index, candidate) in flows.iter().enumerate() {
        let dominated = verified_limit.is_none()
            && candidate.supported
            && result.ranked.first().is_some_and(|current| {
                candidate.optimistic.compare(&current.score, exact_out).is_lt()
            });
        let comparison = if let Some(next) = pending.take() {
            next?
        } else if dominated {
            Some(json!({"status":"SHARED_ZERO_FEE_BOUND_DOMINATED",
                        "candidateHash":candidate.evidence["candidateHash"],"attempts":0}))
        } else {
            let remaining = shared_attempts_remaining(
                &selected.response()["quality"]["costRanking"],
                ordered_available,
                additional_attempts,
                crate::state_policy::quote_fee_attempts().map_or(0, |fees| fees.snapshot().0),
                config.config.simulation.candidate_cost_max_plans,
            );
            let prepare = |i: usize| {
                prepare_shared(
                    config,
                    backend,
                    &selected,
                    &flows[i],
                    deadline,
                    remaining,
                    verified_limit.is_some(),
                    ordered_available,
                )
            };
            let current = staged
                .take()
                .filter(|_| remaining > 0 && Instant::now() < deadline)
                .unwrap_or_else(|| prepare(index))?;
            let compare = |i: usize, prepared, reservation| {
                compare_shared(
                    config,
                    backend,
                    &selected,
                    prepared,
                    deadline,
                    remaining > (i - index) as u64 + 1
                        && flows[i + 1..].iter().any(|c| c.supported),
                    reservation,
                )
            };
            let pair = reserve_shared_pair(
                &flows[index..],
                exact_out,
                remaining,
                deadline,
                &backend.permits,
                || {
                    if !matches!(current, SharedPreflight::Ready(_)) {
                        return false;
                    }
                    // Retain skips and errors for the next iteration. A lost
                    // permit race must not repeat binding or valuation either.
                    staged = Some(prepare(index + 1));
                    matches!(staged, Some(Ok(SharedPreflight::Ready(_))))
                },
            );
            if let Some((first, second)) = pair {
                let next = staged.take().expect("second preflight passed")?;
                let (current, next) = tokio::join!(
                    biased;
                    Box::pin(compare(index, current, Some(first))),
                    Box::pin(compare(index + 1, next, Some(second))),
                );
                pending = Some(next);
                current?
            } else {
                compare(index, current, None).await?
            }
        };
        if let Some(mut comparison) = comparison {
            additional_attempts += comparison["attempts"].as_u64().unwrap_or(0);
            if comparison["status"] == "SIMULATION_BUDGET_EXHAUSTED" {
                response["quality"]["costRanking"]["sharedSimulationBudgetExhausted"] = true.into();
            }
            if comparison["status"] == "SIMULATION_DEADLINE_EXHAUSTED" {
                response["quality"]["costRanking"]["sharedSimulationDeadlineHit"] = true.into();
                result.refinement_deadline_hit = true;
            }
            if comparison["reason"] == "SIMULATION_ATTEMPT_DEADLINE" {
                shared_attempt_deadline_hits += 1;
            }
            if comparison["reason"]
                .as_str()
                .is_some_and(retryable_worker_absence)
            {
                response["quality"]["costRanking"]["sharedSimulationRetryable"] = true.into();
            }
            let (field, kind) = match candidate.flow {
                SharedFlow::Suffix => ("sharedSuffixComparison", "SHARED_SUFFIX"),
                SharedFlow::Prefix => ("sharedPrefixComparison", "SHARED_PREFIX"),
                SharedFlow::Dag => ("sharedDagComparison", "SHARED_DAG"),
            };
            let outranks_ordered = !ordered_available || comparison["preferred"] == kind;
            if let (Some(hash), Some(status)) =
                (comparison["candidateHash"].as_str(), comparison["status"].as_str())
            {
                result.observe_fee_status(hash, status, comparison["reason"].as_str());
            }
            if (!ordered_available || ordered_fees_complete) && comparison["status"] == "COMPARED"
                && (outranks_ordered || verified_limit.is_some())
            {
                let shared = &comparison["shared"];
                let parse_amount = |field: &str| -> Result<Amount> {
                    shared[field]
                        .as_str()
                        .and_then(|value| value.parse().ok())
                        .ok_or_else(|| err("CANDIDATE_COST_DISCLOSURE_BINDING"))
                };
                let score = SharedObjective::new(
                    parse_amount("input")?,
                    parse_amount("output")?,
                    &parse_amount("feeAtoms")?,
                    exact_out,
                );
                let rank = result.rank(&score, exact_out);
                if rank < retain_limit {
                    let costs = &shared["execution"]["costs"];
                    let mut choice = json!({
                        "kind":kind,
                        "basisPlanHash":comparison["basisPlanHash"],
                        "sharedBasisPlanHash":comparison["sharedBasisPlanHash"],
                        "candidateHash":comparison["candidateHash"],
                        "bindingHash":shared["bindingHash"],
                        "input":shared["input"],
                        "output":shared["output"],
                        "objectiveAtoms":shared["objectiveAtoms"],
                        "feeAtoms":shared["feeAtoms"],
                        "maxSellAmount":shared["maxSellAmount"],
                        "minBuyAmount":shared["minBuyAmount"],
                        "executionBlockHash":backend.fixture().execution_environment.block_hash,
                        "executionFeeNative":costs["gasNative"],
                        "payerNetNativeDebit":costs["payerNetNativeDebit"],
                        "priceBookHash":comparison["priceBookHash"],
                        "publicationRevision":comparison["publicationRevision"],
                        "scope":comparison["scope"],
                        "steps":candidate.evidence["candidate"]["steps"],
                    });
                    if costs["chainFeeCompleteness"] == crate::arbitrum_fee::SCOPE {
                        choice["arbitrumFeeEstimateHash"] =
                            xone_domain::hash(&costs["arbitrumFeeEstimate"])?.into();
                    }
                    choice["selectionHash"] = xone_domain::hash(&choice)?.into();
                    result.retain(rank, retain_limit, PreferredShared {
                        score,
                        outranks_ordered,
                        choice,
                        execution: shared["execution"].clone(),
                    });
                }
            }
            if let Some(index) = candidate.alternative_index {
                let support = match comparison["status"].as_str() {
                    Some("COMPARED") => Some(true),
                    Some(status) if status.ends_with("_EXECUTOR_UNAVAILABLE") => Some(false),
                    _ => None,
                };
                if let Some(supported) = support {
                    response["quality"]["sharedExecutionCandidates"][index]["executionSupported"] = supported.into();
                }
                comparison["flow"] = candidate.flow.quality_field().into();
                comparison["sharedBasisPlanHash"] = candidate.evidence["basisPlanHash"].clone();
                if let Some(shared) = comparison.get_mut("shared").and_then(Value::as_object_mut) {
                    if let Some(execution) = shared.remove("execution") {
                        shared.insert("executionEvidenceHash".into(), xone_domain::hash(&execution)?.into());
                    }
                }
                alternative_comparisons.push(comparison);
            } else {
                response["quality"]["costRanking"][field] = comparison;
            }
        }
    }
    if additional_attempts > 0 {
        response["quality"]["costRanking"]["sharedSimulationAttempts"] = additional_attempts.into();
    }
    if shared_attempt_deadline_hits > 0 {
        response["quality"]["costRanking"]["sharedSimulationAttemptDeadlineHits"] =
            shared_attempt_deadline_hits.into();
    }
    let ranking = &mut response["quality"]["costRanking"];
    if !alternative_comparisons.is_empty() {
        ranking["sharedAlternativeComparisons"] = alternative_comparisons.into();
    }
    if shared_attempt_deadline_hits > 0
        || ranking["sharedSimulationBudgetExhausted"] == true
        || ranking["sharedSimulationDeadlineHit"] == true
    {
        ranking["simulationBudgetExhausted"] = true.into();
        response["quality"]["budgetExhausted"] = true.into();
    }
    backend.check_current_prices()?;
    Ok(result)
}

fn apply_shared_selection(
    selected: &Selection,
    quote: &mut Value,
    choice: &Value,
    execution: &Value,
    exact_out: bool,
) -> Result<()> {
    let bad = || err("CANDIDATE_COST_DISCLOSURE_BINDING");
    let gross = choice["scope"] == SHARED_GROSS_SCOPE;
    if gross {
        if quote["quality"]["costRanking"]["costAdjustmentApplied"] != false || !execution.is_null() {
            return Err(bad());
        }
    } else {
        recheck_execution_selection(choice, execution, selected.context(), exact_out)?;
    }
    let input: Amount = serde_json::from_value(choice["input"].clone()).map_err(|_| bad())?;
    let output: Amount = serde_json::from_value(choice["output"].clone()).map_err(|_| bad())?;
    let steps = choice["steps"]
        .as_array()
        .filter(|steps| !steps.is_empty())
        .ok_or_else(bad)?;
    let mut pool_ids = Vec::new();
    for step in steps {
        let edges = step["edges"]
            .as_array()
            .filter(|edges| !edges.is_empty())
            .ok_or_else(bad)?;
        for edge in edges {
            pool_ids.push(edge["pool_id"].as_str().ok_or_else(bad)?);
        }
    }
    let protocols = selected.view().protocol_bindings(pool_ids)?;
    let fields = quote.as_object_mut().ok_or_else(bad)?;
    let mut ordered = serde_json::Map::new();
    for field in [
        "consumedIn",
        "grossBuyAmount",
        "minBuyAmount",
        "costs",
        "routes",
        "protocolViewIds",
        "routeSettlements",
        "routeSettlementHash",
        "requiredSellAmount",
        "maxSellAmount",
        "unusedInputBudget",
        "outputSurplus",
        "intermediateSurplus",
    ] {
        if let Some(value) = fields.remove(field) {
            ordered.insert(field.into(), value);
        }
    }
    ordered.insert("planHash".into(), quote["planHash"].clone());
    let mut bounds = serde_json::Map::new();
    if let Some(quality) = quote["quality"].as_object_mut() {
        replace_grid_position(quality, &mut ordered, None);
        for key in ["objectiveBound", "graphObjectiveBound", "singleRouteBaseline"] {
            if let Some(value) = quality.remove(key) {
                bounds.insert(key.into(), value);
            }
        }
    }
    if !bounds.is_empty() {
        ordered.insert("amountComparison".into(), bounds.into());
    }
    let mut costs = if gross {
        let activation = ordered["costs"]["ignoredConfiguredActivationCostBuyToken"]
            .as_str().and_then(|value| value.parse().ok()).ok_or_else(bad)?;
        super::cost_fallback::costs(&activation)
    } else {
        let mut costs = execution["costs"].clone();
        for field in [
            "proposalActivationCostBuyToken",
            "ignoredConfiguredActivationCostBuyToken",
            "configuredActivationCostApplied",
        ] {
            costs[field] = ordered["costs"][field].clone();
        }
        costs["scope"] = "SELECTED_LOCAL_SHARED_TRANSACTION".into();
        costs["tokenValuationStatus"] = "CONFIGURED_ORACLE_AUTHORIZED_WITH_PER_SIDE_AVAILABILITY".into();
        costs["rankingObjective"] = json!({
            "token": cost_token(selected.context(), exact_out),
            "signedAmountAtoms": choice["objectiveAtoms"],
            "feeAtoms": choice["feeAtoms"],
            "chainFeeCompleteness": costs["chainFeeCompleteness"],
        });
        costs["sourceEvidence"] = json!({
            "kind":"SAME_SELECTED_SHARED_LOCAL_EXECUTION", "planHash":quote["planHash"],
            "candidateHash":choice["candidateHash"], "sharedBasisPlanHash":choice["sharedBasisPlanHash"],
            "bindingHash":choice["bindingHash"], "bundleHash":execution["bundleHash"],
            "workerHash":execution["workerHash"], "quoteViewId":quote["quoteViewId"],
            "snapshotRef":quote["snapshotRef"], "priceBookHash":choice["priceBookHash"],
            "publicationRevision":choice["publicationRevision"], "productionVerified":false,
        });
        costs
    };
    costs["executionSelectionHash"] = choice["selectionHash"].clone();
    costs["completeQuoteCosts"] = false.into();
    costs["quoteRankingApplied"] = (!gross).into();
    if exact_out {
        let budget: Amount =
            serde_json::from_value(quote["inputBudget"].clone()).map_err(|_| bad())?;
        let target: Amount = serde_json::from_value(quote["buyAmount"].clone()).map_err(|_| bad())?;
        if input > budget || output < target {
            return Err(bad());
        }
        quote["requiredSellAmount"] = choice["input"].clone();
        quote["maxSellAmount"] = choice["maxSellAmount"].clone();
        quote["unusedInputBudget"] = Amount(budget.0 - &input.0).to_string().into();
        quote["outputSurplus"] = Amount(&output.0 - target.0).to_string().into();
        quote["intermediateSurplus"] = json!({});
    } else if quote["sellAmount"] != choice["input"] || quote["refund"] != "0" {
        return Err(bad());
    }
    quote["consumedIn"] = choice["input"].clone();
    quote["grossBuyAmount"] = choice["output"].clone();
    quote["minBuyAmount"] = choice["minBuyAmount"].clone();
    quote["protocolViewIds"] = json!(protocols);
    quote["routes"] = choice["steps"].clone();
    quote["routeKind"] = choice["kind"].clone();
    quote["executionSelectionHash"] = choice["selectionHash"].clone();
    quote["costs"] = costs;
    if !gross {
        quote["verification"]["reason"] = "SHARED_EXECUTION_SIMULATED_WITH_LOCAL_STATE".into();
    }
    quote["quality"]["orderedExecution"] = ordered.into();
    quote["quality"]["optimalityClaim"] =
        if gross {
            "GROSS_RANKED_INDEPENDENTLY_VERIFIED_CANDIDATES"
        } else {
            fee_claim(&execution["costs"], true)
        }.into();
    let ranking = &mut quote["quality"]["costRanking"];
    if gross && selected.context().chain_key == "evm:42161" {
        ranking["chainFeeCompleteness"] = "UNAVAILABLE".into();
    }
    if choice["scope"] == SHARED_ONLY_FEE_SCOPE {
        ranking["scope"] = SHARED_ONLY_FEE_SCOPE.into();
        ranking["costAdjustmentApplied"] = true.into();
        ranking["chainFeeCompleteness"] = execution["costs"]["chainFeeCompleteness"].clone();
        ranking["priceBookHash"] = choice["priceBookHash"].clone();
        ranking["publicationRevision"] = choice["publicationRevision"].clone();
        ranking["objective"] = if exact_out {
            "MINIMUM_INPUT_PLUS_CANDIDATE_COST"
        } else {
            "MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST"
        }.into();
    }
    for field in ["sharedSuffixComparison", "sharedPrefixComparison", "sharedDagComparison"] {
        if ranking[field]["candidateHash"] == choice["candidateHash"] {
            ranking[field]["appliedToQuote"] = true.into();
        }
    }
    if let Some(alternatives) = ranking["sharedAlternativeComparisons"].as_array_mut() {
        for comparison in alternatives {
            if comparison["candidateHash"] == choice["candidateHash"] {
                comparison["appliedToQuote"] = true.into();
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
struct SharedObjective {
    net: num_bigint::BigInt,
    input: Amount,
    output: Amount,
}

impl SharedObjective {
    fn new(input: Amount, output: Amount, fee: &Amount, exact_out: bool) -> Self {
        let net = fee_adjusted_objective(if exact_out { &input } else { &output }, fee, exact_out);
        Self { net, input, output }
    }

    fn compare(&self, other: &Self, exact_out: bool) -> RankOrder {
        if exact_out {
            other
                .net
                .cmp(&self.net)
                .then_with(|| other.input.cmp(&self.input))
                .then_with(|| self.output.cmp(&other.output))
        } else {
            self.net
                .cmp(&other.net)
                .then_with(|| self.output.cmp(&other.output))
        }
    }
}

struct SharedFeeCandidate<'a> {
    flow: SharedFlow,
    evidence: &'a Value,
    alternative_index: Option<usize>,
    supported: bool,
    optimistic: SharedObjective,
}

fn shared_fee_order(
    quality: &Value,
    exact_out: bool,
    supports_scope: impl Fn(SharedFlow) -> bool,
) -> Result<Vec<SharedFeeCandidate<'_>>> {
    let mut candidates = Vec::new();
    let alternatives = quality["sharedExecutionCandidates"].as_array();
    for flow in FLOWS {
        let field = flow.quality_field();
        let scope_supported = supports_scope(flow);
        let rows = std::iter::once((None, &quality[field])).chain(
            alternatives.into_iter().flatten().enumerate()
                .filter(|(_, row)| row["flow"] == field)
                .map(|(index, row)| (Some(index), row)),
        );
        for (alternative_index, row) in rows {
            if !row["candidateHash"].is_string() {
                continue;
            }
            let parse_amount = |field: &str| -> Result<Amount> {
                row["candidate"][field]
                    .as_str()
                    .and_then(|value| value.parse().ok())
                    .ok_or_else(|| err("CANDIDATE_COST_DISCLOSURE_BINDING"))
            };
            candidates.push(SharedFeeCandidate {
                flow,
                evidence: row,
                alternative_index,
                supported: row["executionSupported"] != false && scope_supported,
                optimistic: SharedObjective::new(
                    parse_amount("sellAmount")?, parse_amount("buyAmount")?, &Amount::zero(), exact_out,
                ),
            });
        }
    }
    // A zero-fee objective bounds every candidate's actual score. Use it to
    // spend simulation budget, then rank only with audited execution fees.
    candidates.sort_by(|left, right| {
        right.supported.cmp(&left.supported)
            .then_with(|| right.optimistic.compare(&left.optimistic, exact_out))
    });
    Ok(candidates)
}

fn shared_attempts_remaining(
    ranking: &Value,
    ordered_available: bool,
    additional_attempts: u64,
    used: usize,
    limit: usize,
) -> u64 {
    let prior_attempts = ranking["simulationAttempts"].as_u64()
        .unwrap_or(if ordered_available { u64::MAX } else { 0 });
    (limit as u64)
        .saturating_sub(prior_attempts.saturating_add(additional_attempts).max(used as u64))
}

fn reserve_shared_pair(
    queue: &[SharedFeeCandidate<'_>],
    exact_out: bool,
    remaining: u64,
    deadline: Instant,
    permits: &Arc<Semaphore>,
    prepare_next: impl FnOnce() -> bool,
) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
    let [first, second, ..] = queue else { return None };
    // Non-negative fees cannot make the first score strictly dominate an
    // equal bound. Unequal bounds must wait for FAST pruning after execution.
    if remaining < 2
        || !first.supported
        || !second.supported
        || !first.optimistic.compare(&second.optimistic, exact_out).is_eq()
        || permits.available_permits() < 2
        || Instant::now() >= deadline
        || !prepare_next()
        || Instant::now() >= deadline
    {
        return None;
    }
    // All or nothing: competing requests can still take a lone free slot.
    let mut pair = permits.clone().try_acquire_many_owned(2).ok()?;
    Some((pair.split(1)?, pair))
}

enum SharedPreflight<'a> {
    Skip(Option<Value>),
    Ready(Box<PreparedShared<'a>>),
}

struct PreparedShared<'a> {
    flow: SharedFlow,
    candidate_hash: &'a str,
    candidate_basis_hash: &'a str,
    binding: SharedBinding,
    valuation: Value,
    baseline: Option<(String, Amount, SharedObjective)>,
    ordered_input: &'a Amount,
    ordered_output: &'a Amount,
    exact_out: bool,
}

fn shared_kind(flow: SharedFlow) -> &'static str {
    match flow {
        SharedFlow::Prefix => "SHARED_PREFIX",
        SharedFlow::Suffix => "SHARED_SUFFIX",
        SharedFlow::Dag => "SHARED_DAG",
    }
}

struct SharedBinding {
    hash: String,
    input: Amount,
    output: Amount,
    max_sell: Amount,
    min_buy: Amount,
}

fn shared_binding(
    config: &ConfigSnapshot,
    backend: &LocalSimulation,
    selected: &Selection,
    flow: SharedFlow,
    candidate_hash: &str,
) -> Result<Option<SharedBinding>> {
    match flow {
        SharedFlow::Prefix => backend.shared_prefix_binding(config, selected, candidate_hash).map(|binding| {
            binding.map(|binding| SharedBinding {
                hash: binding.bound.binding_hash,
                input: binding.bound.sell_amount,
                output: binding.bound.buy_amount,
                max_sell: binding.bound.max_sell_amount,
                min_buy: binding.bound.min_buy_amount,
            })
        }),
        SharedFlow::Suffix => backend.shared_suffix_binding(config, selected, candidate_hash).map(|binding| {
            binding.map(|binding| SharedBinding {
                hash: binding.bound.binding_hash,
                input: binding.bound.sell_amount,
                output: binding.bound.buy_amount,
                max_sell: binding.bound.max_sell_amount,
                min_buy: binding.bound.min_buy_amount,
            })
        }),
        SharedFlow::Dag => backend.shared_dag_binding(config, selected, candidate_hash).map(|binding| {
            binding.map(|binding| SharedBinding {
                hash: binding.bound.binding_hash,
                input: binding.bound.sell_amount,
                output: binding.bound.buy_amount,
                max_sell: binding.bound.max_sell_amount,
                min_buy: binding.bound.min_buy_amount,
            })
        }),
    }
}

fn shared_binding_outside_scope(code: &str) -> bool {
    executor_outside_scope(code) || matches!(code,
        "EXECUTION_TARGET_NOT_ALLOWED" | "EXECUTION_FUNDS_CONTEXT"
            | "EXECUTION_FACTORY_CODE_MISMATCH" | "EXECUTION_PATH_MISMATCH")
}

const SHARED_ONLY_FEE_SCOPE: &str = "LOCAL_EVM_SHARED_EXECUTION_FEES";

#[allow(clippy::too_many_arguments)]
fn prepare_shared<'a>(
    config: &ConfigSnapshot,
    backend: &LocalSimulation,
    selected: &'a Selection,
    ranked: &SharedFeeCandidate<'a>,
    deadline: Instant,
    remaining_attempts: u64,
    compare_below_ordered: bool,
    ordered_available: bool,
) -> Result<SharedPreflight<'a>> {
    use SharedPreflight::Skip;
    let quote = selected.response();
    let flow = ranked.flow;
    let preferred_shared = shared_kind(flow);
    let candidate = ranked.evidence;
    let Some(candidate_hash) = candidate["candidateHash"].as_str() else {
        return Ok(Skip(None));
    };
    let candidate_basis_hash = candidate["basisPlanHash"]
        .as_str()
        .ok_or_else(|| err("CANDIDATE_COST_DISCLOSURE_BINDING"))?;
    let ranking = &quote["quality"]["costRanking"];
    let ordered = &ranking["selectedExecution"];
    let status = |code: &str| json!({"status":code,"candidateHash":candidate_hash,"attempts":0});
    let skip = |code: &str| Skip(Some(status(code)));
    if ordered_available && ordered["verification"]["success"] != true {
        return Ok(skip("ORDERED_EXECUTION_UNAVAILABLE"));
    }
    if !ranked.supported {
        return Ok(skip(&format!(
            "{preferred_shared}_EXECUTOR_UNAVAILABLE"
        )));
    }
    if Instant::now() >= deadline {
        return Ok(skip("SIMULATION_DEADLINE_EXHAUSTED"));
    }
    if remaining_attempts == 0 {
        return Ok(skip("SIMULATION_BUDGET_EXHAUSTED"));
    }
    let binding = shared_binding(config, backend, selected, flow, candidate_hash);
    let binding = match binding {
        Ok(Some(binding)) => binding,
        Ok(None) => {
            return Ok(skip(&format!(
                "{preferred_shared}_EXECUTOR_UNAVAILABLE"
            )))
        }
        Err(e) if executor_outside_scope(&e.0)
            || (ranked.alternative_index.is_some() && shared_binding_outside_scope(&e.0)) => {
            let mut unavailable = status(&format!("{preferred_shared}_EXECUTOR_UNAVAILABLE"));
            unavailable["reason"] = e.0.into();
            return Ok(Skip(Some(unavailable)));
        }
        Err(e) => return Err(e),
    };
    if ordered_available && ordered["costs"]["scope"] != "DECLARED_LOCAL_EVM_TRANSACTION" {
        return Ok(skip("ORDERED_FEE_SCOPE_UNSUPPORTED"));
    }
    let context = selected.context();
    let (ordered_input, ordered_output, exact_out) = match selected {
        Selection::ExactIn(q) => (
            &q.plan.allocation.sell_amount,
            &q.plan.allocation.gross_buy_amount,
            false,
        ),
        Selection::ExactOut(q) => (
            &q.plan.allocation.required_input,
            q.plan.allocation.gross_output(),
            true,
        ),
    };
    let Some((price_book, revision)) = backend.price_identity() else {
        return Ok(skip(&format!("{preferred_shared}_VALUATION_UNAVAILABLE")));
    };
    let valuation = json!({"priceBookHash":price_book,"publicationRevision":revision});
    let baseline = if ordered_available {
        let hash = backend.candidate_binding(config, selected)?;
        let Some(fee) = audited_cost(ordered, &hash, context, ordered_input, ordered_output, exact_out)? else {
            return Ok(skip("ORDERED_VALUATION_UNAVAILABLE"));
        };
        if !valuation_matches(&valuation, ranking)
            || !valuation_matches(&valuation, &ordered["costs"]["transactionEconomics"])
        {
            return Err(err("CANDIDATE_COST_VALUATION_BINDING"));
        }
        let objective = SharedObjective::new(ordered_input.clone(), ordered_output.clone(), &fee, exact_out);
        let upper_bound = SharedObjective::new(binding.input.clone(), binding.output.clone(), &Amount::zero(), exact_out);
        if !compare_below_ordered && upper_bound.compare(&objective, exact_out).is_lt() {
            return Ok(skip("SHARED_ZERO_FEE_BOUND_DOMINATED"));
        }
        Some((hash, fee, objective))
    } else {
        None
    };
    Ok(SharedPreflight::Ready(Box::new(PreparedShared {
        flow,
        candidate_hash,
        candidate_basis_hash,
        binding,
        valuation,
        baseline,
        ordered_input,
        ordered_output,
        exact_out,
    })))
}

async fn compare_shared(
    config: &Arc<ConfigSnapshot>,
    backend: &Arc<LocalSimulation>,
    selected: &Selection,
    prepared: SharedPreflight<'_>,
    deadline: Instant,
    has_alternative: bool,
    reservation: Option<OwnedSemaphorePermit>,
) -> Result<Option<Value>> {
    let ready = match prepared {
        SharedPreflight::Skip(result) => return Ok(result),
        SharedPreflight::Ready(ready) => ready,
    };
    let PreparedShared {
        flow,
        candidate_hash,
        candidate_basis_hash,
        binding: SharedBinding {
            hash: shared_hash,
            input: shared_input,
            output: shared_output,
            max_sell,
            min_buy,
        },
        valuation,
        baseline,
        ordered_input,
        ordered_output,
        exact_out,
    } = *ready;
    let quote = selected.response();
    let context = selected.context();
    let preferred_shared = shared_kind(flow);
    let ordered_available = baseline.is_some();
    let price_book = &valuation["priceBookHash"];
    let revision = &valuation["publicationRevision"];
    let status = |code: &str| json!({"status":code,"candidateHash":candidate_hash,"attempts":0});
    let request_attempts = crate::state_policy::quote_fee_attempts();
    let limit = config.config.simulation.candidate_cost_max_plans;
    let execution_deadline = fee_attempt_deadline(
        Instant::now(),
        deadline,
        Duration::from_millis(fee_attempt_timeout_ms(&config.config.simulation, false)),
        has_alternative,
    );
    if Instant::now() >= deadline {
        return Ok(Some(status("SIMULATION_DEADLINE_EXHAUSTED")));
    }
    let candidate = match flow {
        SharedFlow::Prefix => SharedCandidate::Prefix(candidate_hash.into()),
        SharedFlow::Suffix => SharedCandidate::Suffix(candidate_hash.into()),
        SharedFlow::Dag => SharedCandidate::Dag(candidate_hash.into()),
    };
    if request_attempts.as_ref().is_some_and(|fees| !fees.claim_simulation(limit)) {
        return Ok(Some(status("SIMULATION_BUDGET_EXHAUSTED")));
    }
    let shared = match backend
        .clone()
        .execute_shared_reserved(
            config.clone(),
            selected.clone(),
            execution_deadline,
            candidate,
            None,
            reservation,
        )
        .await
    {
        Ok(shared) => shared,
        Err(failure)
            if matches!(failure.code.as_str(), "SIMULATION_TIMEOUT" | "SIMULATION_DEADLINE")
                && execution_deadline == deadline =>
        {
            return Ok(Some(
                json!({"status":"SIMULATION_DEADLINE_EXHAUSTED","candidateHash":candidate_hash,"attempts":1}),
            ));
        }
        Err(failure)
            if matches!(failure.code.as_str(), "SIMULATION_TIMEOUT" | "SIMULATION_DEADLINE")
                && Instant::now() >= execution_deadline =>
        {
            return Ok(Some(
                json!({"status":format!("{preferred_shared}_EXECUTION_UNAVAILABLE"),"reason":"SIMULATION_ATTEMPT_DEADLINE","candidateHash":candidate_hash,"attempts":1}),
            ));
        }
        Err(failure) => {
            return Ok(Some(
                json!({"status":format!("{preferred_shared}_EXECUTION_UNAVAILABLE"),"reason":failure.code,"candidateHash":candidate_hash,"attempts":1}),
            ))
        }
    };
    let shared_fee = assess_evm_execution(
        &shared,
        &shared_hash,
        context,
        &shared_input,
        &shared_output,
        exact_out,
    )?;
    if matches!(shared_fee, CandidateCost::ExecutionRejected) {
        return Ok(Some(
            json!({"status":"SHARED_EXECUTION_REJECTED","candidateHash":candidate_hash,"attempts":1}),
        ));
    }
    if shared["verification"]["success"] != true {
        return Ok(Some(
            json!({"status":format!("{preferred_shared}_EXECUTION_UNAVAILABLE"),"candidateHash":candidate_hash,"attempts":1}),
        ));
    }
    let CandidateCost::Priced(shared_fee) = shared_fee else {
        let mut unavailable = json!({"status":format!("{preferred_shared}_VALUATION_UNAVAILABLE"),"candidateHash":candidate_hash,"attempts":1});
        if missing_arbitrum_fee(&shared) {
            unavailable["reason"] = ARBITRUM_UNAVAILABLE.into();
        }
        return Ok(Some(unavailable));
    };
    let economics = &shared["costs"]["transactionEconomics"];
    if !valuation_matches(&valuation, economics) {
        return Err(err("CANDIDATE_COST_VALUATION_BINDING"));
    }
    let shared_objective = SharedObjective::new(
        shared_input.clone(),
        shared_output.clone(),
        &shared_fee,
        exact_out,
    );
    let preferred = match baseline.as_ref().map(|(_, _, objective)| shared_objective.compare(objective, exact_out)) {
        Some(RankOrder::Equal) => "TIED",
        Some(RankOrder::Less) if quote["routes"].as_array().is_some_and(|routes| routes.len() == 1) => "ORDERED_SINGLE_ROUTE",
        Some(RankOrder::Less) => "ORDERED_SPLIT",
        _ => preferred_shared,
    };
    let mut comparison = json!({
        "status":"COMPARED", "candidateHash":candidate_hash, "basisPlanHash":quote["planHash"],
        "sharedBasisPlanHash":candidate_basis_hash,
        "scope":if ordered_available {"LOCAL_EVM_EXECUTION_FEES"} else {SHARED_ONLY_FEE_SCOPE},
        "appliedToQuote":false, "attempts":1, "preferred":preferred,
        "priceBookHash":price_book,"publicationRevision":revision,
        "shared":{"bindingHash":shared_hash,"input":shared_input,"output":shared_output,
            "maxSellAmount":max_sell,"minBuyAmount":min_buy,
            "feeAtoms":shared_fee,"objectiveAtoms":shared_objective.net.to_string(),"execution":shared},
    });
    if let Some((hash, fee, objective)) = baseline {
        comparison["ordered"] = json!({
            "bindingHash":hash,"input":ordered_input,"output":ordered_output,
            "feeAtoms":fee,"objectiveAtoms":objective.net.to_string(),
        });
    }
    Ok(Some(comparison))
}

fn valuation_matches(ranking: &Value, economics: &Value) -> bool {
    let Ok(Some((book, revision))) = super::transaction_economics::quoted_price_identity(ranking) else {
        return false;
    };
    // Legacy transaction economics omit revision zero. The ranking always
    // pins the revision explicitly, and an explicit null is never a revision.
    economics["priceBookHash"] == book
        && match economics.get("publicationRevision") {
            None => revision == 0,
            Some(value) => value.as_u64() == Some(revision),
        }
}

pub(super) fn recheck_ordered_fee(quote: &Value, replay: &Value, context: &Context) -> Result<()> {
    let ranking = &quote["quality"]["costRanking"];
    if ranking["costAdjustmentApplied"] != true
        || (ranking["scope"] != "LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY"
            && ranking["scope"] != ARBITRUM_RANKING)
    {
        return Ok(());
    }
    let bad = || err("SIMULATION_FAILED");
    let parse = |field: &str| -> Result<Amount> {
        quote[field].as_str().and_then(|value| value.parse().ok()).ok_or_else(bad)
    };
    let planned = &ranking["selectedExecution"];
    let binding = planned["bindingHash"].as_str().ok_or_else(bad)?;
    let fee = audited_cost(replay, binding, context, &parse("consumedIn")?, &parse("grossBuyAmount")?, quote["kind"] == "EXACT_OUT")
        .map_err(|_| bad())?.ok_or_else(bad)?;
    if !valuation_matches(ranking, &replay["costs"]["transactionEconomics"]) {
        return Err(err("NATIVE_VALUATION_QUOTE_PRICE_CHANGED"));
    }
    if ranking["optimizer"]["selected_cost_token_units"] != fee.to_string()
        || planned["costs"]["gasNative"] != replay["costs"]["gasNative"]
        || planned["costs"]["payerNetNativeDebit"] != replay["costs"]["payerNetNativeDebit"]
        || planned["costs"]["arbitrumFeeEstimate"] != replay["costs"]["arbitrumFeeEstimate"]
    {
        return Err(bad());
    }
    Ok(())
}

pub(crate) fn recheck_execution_selection(
    choice: &Value,
    response: &Value,
    context: &Context,
    exact_out: bool,
) -> Result<()> {
    let bad = || err("EXECUTION_SELECTION_HASH_MISMATCH");
    let parse = |field: &str| -> Result<Amount> {
        choice[field]
            .as_str()
            .and_then(|value| value.parse().ok())
            .ok_or_else(bad)
    };
    let binding = choice["bindingHash"].as_str().ok_or_else(bad)?;
    let input = parse("input")?;
    let output = parse("output")?;
    let maximum = parse("maxSellAmount")?;
    let minimum = parse("minBuyAmount")?;
    if input > maximum || output < minimum {
        return Err(bad());
    }
    if exact_out {
        if response["outcome"]["unused_input_budget"] != Amount(maximum.0 - &input.0).to_string()
            || output != minimum
        {
            return Err(bad());
        }
    } else if input != maximum {
        return Err(bad());
    }
    let fee = audited_cost(response, binding, context, &input, &output, exact_out)
        .map_err(|_| bad())?;
    if choice["scope"] == SHARED_GROSS_SCOPE {
        if response["verification"]["success"] != true
            || !choice["feeAtoms"].is_null()
            || !choice["priceBookHash"].is_null()
            || choice["objectiveAtoms"] != if exact_out { input.to_string() } else { output.to_string() }
        {
            return Err(bad());
        }
        return Ok(());
    }
    let fee = fee.ok_or_else(bad)?;
    let costs = &response["costs"];
    if !valuation_matches(choice, &costs["transactionEconomics"]) {
        return Err(err("NATIVE_VALUATION_QUOTE_PRICE_CHANGED"));
    }
    let objective =
        fee_adjusted_objective(if exact_out { &input } else { &output }, &fee, exact_out);
    if parse("executionFeeNative")?.to_string() != costs["gasNative"]
        || parse("payerNetNativeDebit")?.to_string() != costs["payerNetNativeDebit"]
        || (context.chain_key == "evm:42161"
            && choice["arbitrumFeeEstimateHash"] != xone_domain::hash(&costs["arbitrumFeeEstimate"])?)
        || fee != parse("feeAtoms")?
        || choice["objectiveAtoms"] != objective.to_string()
    {
        return Err(bad());
    }
    Ok(())
}

/// Publish only the selected, successfully executed plan's partial costs. The
/// map identity and parent-audited amounts are checked again at publication.
pub(crate) fn disclose(
    quote: &mut Value,
    ranking: &Value,
    context: &Context,
    plan_hash: &str,
    input: &Amount,
    output: &Amount,
) -> Result<Option<Value>> {
    let bad = || err("CANDIDATE_COST_DISCLOSURE_BINDING");
    if ranking["selectedPlanHash"] != plan_hash || quote["planHash"] != plan_hash {
        return Err(bad());
    }
    let execution = &ranking["selectedExecution"];
    if execution != &ranking["candidateExecutions"][plan_hash] {
        return Err(bad());
    }
    if ranking["version"] == "xone-solana-candidate-execution-costs/1" {
        return disclose_solana(quote, ranking, context, plan_hash, input, output);
    }
    if execution.is_null() || execution["verification"]["success"] != true {
        if ranking["costAdjustmentApplied"] == true {
            return Err(bad());
        }
        return Ok(None);
    }
    if execution["quoteKind"] != quote["kind"] {
        return Err(bad());
    }
    let binding = execution["bindingHash"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(bad)?;
    let exact_out = quote["kind"] == "EXACT_OUT";
    let cost = audited_cost(execution, binding, context, input, output, exact_out)?;
    let economics = &execution["costs"]["transactionEconomics"];
    let has_price_book = ranking["priceBookHash"].is_string() && !economics.is_null();
    if has_price_book && !valuation_matches(ranking, economics) {
        return Err(bad());
    }
    let original = quote["costs"].clone();
    let mut costs = execution["costs"].clone();
    if !costs.is_object()
        || costs["totalNativeEstimate"] != Value::Null
        || costs["netBuyAmountEstimate"] != Value::Null
        || costs["netSellAmountEstimate"] != Value::Null
        || costs["deductedFromQuoteOutput"] != false
    {
        return Err(bad());
    }
    // Preserve the existing declaration that unvalued activation penalties do
    // not become transaction fees or silently alter the gross output.
    for field in [
        "proposalActivationCostBuyToken",
        "ignoredConfiguredActivationCostBuyToken",
        "configuredActivationCostApplied",
    ] {
        costs[field] = original[field].clone();
    }
    costs["scope"] = if costs["scope"] == "DECLARED_LOCAL_WRAP_APPROVAL_AND_SWAP" {
        "SELECTED_LOCAL_WRAP_APPROVAL_AND_SWAP"
    } else if costs["scope"] == "DECLARED_LOCAL_WRAP_AND_SWAP" {
        "SELECTED_LOCAL_WRAP_AND_SWAP"
    } else if costs["scope"] == "DECLARED_LOCAL_APPROVAL_AND_SWAP" {
        "SELECTED_LOCAL_APPROVAL_AND_SWAP"
    } else {
        "SELECTED_LOCAL_CANDIDATE_TRANSACTION"
    }
    .into();
    costs["selectedPlanHash"] = plan_hash.into();
    costs["completeQuoteCosts"] = false.into();
    costs["quoteRankingApplied"] = ranking["costAdjustmentApplied"].clone();
    costs["tokenValuationStatus"] = if cost.is_some() {
        "CONFIGURED_ORACLE_AUTHORIZED_WITH_PER_SIDE_AVAILABILITY"
    } else {
        "UNAVAILABLE"
    }
    .into();
    if ranking["costAdjustmentApplied"] == true {
        let cost = cost.ok_or_else(bad)?;
        let (amount, token) = if exact_out {
            (input, &context.sell_token)
        } else {
            (output, &context.buy_token)
        };
        let objective = fee_adjusted_objective(amount, &cost, exact_out).to_string();
        if ranking["optimizer"]["selected_cost_token_units"] != cost.to_string()
            || ranking["optimizer"]["signed_objective_token_units"] != objective
        {
            return Err(bad());
        }
        costs["rankingObjective"] = json!({
            "token": token,
            "signedAmountAtoms": objective,
            "feeAtoms": cost,
            "chainFeeCompleteness": costs["chainFeeCompleteness"],
        });
    }
    costs["sourceEvidence"] = json!({"kind":"SAME_SELECTED_PLAN_LOCAL_EXECUTION",
        "planHash":plan_hash,"bindingHash":binding,"bundleHash":execution["bundleHash"],
        "workerHash":execution["workerHash"],"quoteViewId":quote["quoteViewId"],
        "snapshotRef":quote["snapshotRef"],"productionVerified":false});
    if has_price_book {
        costs["sourceEvidence"]["priceBookHash"] = ranking["priceBookHash"].clone();
        costs["sourceEvidence"]["publicationRevision"] = ranking["publicationRevision"].clone();
    }
    quote["costs"] = costs;
    Ok(None)
}

pub(super) fn bind_solana_fee(identity: &mut Value, ranking: Option<&Value>) -> Result<()> {
    let Some(ranking) =
        ranking.filter(|value| value["version"] == "xone-solana-candidate-execution-costs/1")
    else {
        return Ok(());
    };
    let execution = &ranking["selectedExecution"];
    let comparison = ranking.get("solanaSingleRouteComparison");
    if execution.is_null() {
        if comparison.is_some() {
            return Err(err("SOLANA_CANDIDATE_COST_BINDING"));
        }
        return Ok(());
    }
    let bad = || err("SOLANA_CANDIDATE_COST_BINDING");
    let binding = execution["bindingHash"].as_str().ok_or_else(bad)?;
    let priced = ranking["costAdjustmentApplied"].as_bool().ok_or_else(bad)?;
    identity["solana_fee_binding"] =
        json!({"evidence_hash":binding,"cost_adjustment_applied":priced});
    if let Some(comparison) = comparison {
        solana_baseline::verify_sources(ranking, comparison)?;
        identity["solana_fee_binding"]["single_route_comparison_hash"] =
            xone_domain::hash(comparison)?.into();
    }
    Ok(())
}

fn cost_token(context: &Context, exact_out: bool) -> &str {
    if exact_out {
        &context.sell_token
    } else {
        &context.buy_token
    }
}

fn solana_fee_uses_native_units(token: &str) -> bool {
    matches!(
        token,
        xone_domain::pump::NATIVE_SOL | xone_domain::pump_amm::WSOL
    )
}

fn verify_solana_seal(evidence: &Value) -> Result<()> {
    let bad = || err("SOLANA_CANDIDATE_COST_BINDING");
    let mut data = evidence.clone();
    let seal = data
        .as_object_mut()
        .and_then(|obj| obj.remove("bindingHash"))
        .ok_or_else(bad)?;
    if seal.as_str() != Some(xone_domain::hash(&data)?.as_str()) {
        return Err(bad());
    }
    Ok(())
}

fn audit_solana_binding(
    evidence: &Value,
    context: &Context,
    plan_hash: &str,
    snapshot: &xone_domain::SnapshotRef,
) -> Result<()> {
    let bad = || err("SOLANA_CANDIDATE_COST_BINDING");
    verify_solana_seal(evidence)?;
    let bank = &evidence["feeBank"];
    if let Some(price) = bank.get("computeUnitPriceMicroLamports") {
        let raw = price.as_str().ok_or_else(bad)?;
        let price = raw.parse::<u64>().map_err(|_| bad())?;
        let units = bank["computeUnitLimit"].as_u64().ok_or_else(bad)?;
        let priority = price.checked_mul(units).ok_or_else(bad)?.div_ceil(1_000_000);
        if price == 0 || price.to_string() != raw || price > u64::MAX / 1_400_000
            || !(200_000..=1_400_000).contains(&units) || units % 200_000 != 0
            || bank["priorityFeeLamports"] != priority.to_string()
            || bank["networkFeeLamports"].as_str().and_then(|v| v.parse::<u64>().ok())
                .is_none_or(|fee| fee < priority)
        {
            return Err(bad());
        }
    } else if bank.get("priorityFeeLamports").is_some() || bank.get("computeUnitLimit").is_some() {
        return Err(bad());
    }
    if evidence["snapshotRef"] != json!(snapshot)
        || evidence["feeBank"]["slot"].as_u64() != Some(snapshot.block.number_or_slot)
        || evidence["feeBank"]["blockhash"] != snapshot.block.hash
        || evidence["quoteBankCoverage"]["authority"] != "OWNER_VERSIONED_QUOTE_ACCOUNTS"
        || evidence["caller"] != context.caller
        || evidence["recipient"] != context.recipient
        || evidence["sellToken"] != context.sell_token
        || evidence["buyToken"] != context.buy_token
        || evidence["planHash"] != plan_hash
    {
        return Err(bad());
    }
    Ok(())
}

fn audited_solana_rejection(
    evidence: &Value,
    context: &Context,
    plan_hash: &str,
    snapshot: &xone_domain::SnapshotRef,
) -> Result<()> {
    audit_solana_binding(evidence, context, plan_hash, snapshot)?;
    let rejection = &evidence["rejection"];
    if rejection["sourceBankUnchanged"] != true
        || !evidence["actualInput"].is_null()
        || !evidence["actualOutput"].is_null()
        || !evidence["feeAtoms"].is_null()
        || !evidence["tokenValuation"].is_null()
    {
        return Err(err("SOLANA_CANDIDATE_REJECTION_BINDING"));
    }
    if rejection["reason"] == "SBF_AMOUNT_MISMATCH" {
        let valid_amount = |field: &str| {
            rejection[field].as_str().is_some_and(|raw| {
                raw.parse::<u64>().is_ok_and(|n| n.to_string() == raw)
            })
        };
        if !valid_amount("observedInput")
            || !valid_amount("observedOutput")
            || !rejection["routeMismatch"].is_boolean()
        {
            return Err(err("SOLANA_CANDIDATE_REJECTION_BINDING"));
        }
        return Ok(());
    }
    let index = rejection["instruction"].as_u64();
    let native = &rejection["nativeError"]["InstructionError"];
    if rejection["reason"] != "SBF_TRANSACTION_FAILED"
        || rejection["unitsConsumed"]
            .as_u64()
            .is_none_or(|units| units == 0)
        || index.is_none_or(|value| value > u64::from(u8::MAX))
        || native
            .as_array()
            .is_none_or(|rows| rows.len() != 2 || rows[0].as_u64() != index)
    {
        return Err(err("SOLANA_CANDIDATE_REJECTION_BINDING"));
    }
    Ok(())
}

pub(super) fn audited_solana_fee(
    evidence: &Value,
    context: &Context,
    plan_hash: &str,
    input: &Amount,
    output: &Amount,
    exact_out: bool,
    snapshot: &xone_domain::SnapshotRef,
) -> Result<Amount> {
    const TOKEN: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
    let bad = || err("SOLANA_CANDIDATE_COST_BINDING");
    let token = cost_token(context, exact_out);
    audit_solana_binding(evidence, context, plan_hash, snapshot)?;
    if !evidence["rejection"].is_null()
        || evidence["actualInput"] != input.to_string()
        || evidence["actualOutput"] != output.to_string()
        || evidence["feeAtoms"] != evidence["feeBank"]["networkFeeLamports"]
        || (!evidence["routeLegs"].is_null() && evidence["routeIntermediateBalancesReconciled"] != true)
        || (token == xone_domain::pump_amm::WSOL
            && evidence[if exact_out {
                "sourceTokenProgram"
            } else {
                "destinationTokenProgram"
            }] != TOKEN)
    {
        return Err(bad());
    }
    let value = evidence["feeAtoms"].as_str().ok_or_else(bad)?;
    let lamports = value.parse::<u64>().map_err(|_| bad())?;
    if lamports.to_string() != value {
        return Err(bad());
    }
    value.parse()
}

fn audited_solana_cost(
    evidence: &Value,
    context: &Context,
    plan_hash: &str,
    input: &Amount,
    output: &Amount,
    exact_out: bool,
    snapshot: &xone_domain::SnapshotRef,
) -> Result<Amount> {
    let native = audited_solana_fee(
        evidence, context, plan_hash, input, output, exact_out, snapshot,
    )?;
    let token = cost_token(context, exact_out);
    if solana_fee_uses_native_units(token) {
        if !evidence["tokenValuation"].is_null() {
            return Err(err("SOLANA_CANDIDATE_COST_VALUATION_BINDING"));
        }
        return Ok(native);
    }
    let genesis = evidence["genesisHash"]
        .as_str()
        .ok_or_else(|| err("SOLANA_CANDIDATE_COST_VALUATION_BINDING"))?;
    crate::solana_valuation::audit(
        &evidence["tokenValuation"],
        &native,
        token,
        &snapshot.block,
        genesis,
        context.deadline_ms,
    )
}

// Reconcile the winner against the executed alternatives, not just the
// optimizer's copy of the winning score. Each message pays its fee once,
// regardless of how many legs or split paths it contains.
fn audit_solana_alternatives(
    ranking: &Value,
    context: &Context,
    snapshot: &xone_domain::SnapshotRef,
    exact_out: bool,
    objective: &BigInt,
) -> Result<Option<Value>> {
    let bad = || err("SOLANA_CANDIDATE_COST_BINDING");
    let selected = &ranking["selectedExecution"];
    let price = &selected["tokenValuation"];
    let candidates = ranking["candidateExecutions"].as_object().ok_or_else(bad)?;
    if candidates.get(selected["planHash"].as_str().ok_or_else(bad)?) != Some(selected) {
        return Err(bad());
    }
    let mut baseline = solana_baseline::BestSingle::default();
    for (plan, execution) in candidates {
        if selected["planHash"].as_str() == Some(plan.as_str()) {
            continue;
        }
        if execution["quoteViewId"] != selected["quoteViewId"]
            || execution["genesisHash"] != selected["genesisHash"]
            || execution["feeBank"]["computeUnitPriceMicroLamports"]
                != selected["feeBank"]["computeUnitPriceMicroLamports"]
        {
            return Err(bad());
        }
        if !execution["rejection"].is_null() {
            audited_solana_rejection(execution, context, plan, snapshot)?;
            continue;
        }
        let valuation = &execution["tokenValuation"];
        if !price.is_null()
            && (!valuation_matches(ranking, valuation)
                || valuation["ratios"] != price["ratios"]
                || valuation["pricedAtMs"] != price["pricedAtMs"])
        {
            return Err(bad());
        }
        let amount = |field: &str| -> Result<Amount> {
            let raw = execution[field].as_str().ok_or_else(bad)?;
            let atoms = raw.parse::<u64>().map_err(|_| bad())?;
            if atoms == 0 || atoms.to_string() != raw {
                return Err(bad());
            }
            Ok(Amount(atoms.into()))
        };
        let input = amount("actualInput")?;
        let output = amount("actualOutput")?;
        if exact_out {
            let target = amount("targetOutput")?;
            if execution["targetOutput"] != selected["targetOutput"]
                || output < target
                || (!execution["routeLegs"].is_null() && output != target)
            {
                return Err(bad());
            }
        } else if execution["actualInput"] != selected["actualInput"]
            || !execution["targetOutput"].is_null() {
            return Err(bad());
        }
        let fee = audited_solana_cost(execution, context, plan, &input, &output, exact_out, snapshot)?;
        let base = if exact_out { &input } else { &output };
        let score = fee_adjusted_objective(base, &fee, exact_out);
        if OrdinaryFeeBounds::improves(&score, objective, exact_out) {
            return Err(bad());
        }
        baseline.consider(execution, score, exact_out)?;
    }
    baseline.comparison(selected, cost_token(context, exact_out), objective, exact_out)
}

fn disclose_solana(
    quote: &mut Value,
    ranking: &Value,
    context: &Context,
    plan_hash: &str,
    input: &Amount,
    output: &Amount,
) -> Result<Option<Value>> {
    let bad = || err("SOLANA_CANDIDATE_COST_BINDING");
    let evidence = &ranking["selectedExecution"];
    let applied = ranking["costAdjustmentApplied"] == true;
    if evidence.is_null() {
        return if applied { Err(bad()) } else { Ok(None) };
    }
    if evidence["quoteViewId"] != quote["quoteViewId"]
        || evidence["feeBank"]["computeUnitPriceMicroLamports"]
            != quote["searchPolicyLimits"]["solanaComputeUnitPriceMicroLamports"]
    {
        return Err(bad());
    }
    crate::solana_simulation::verify_route_binding(quote, evidence)?;
    let snapshot = serde_json::from_value(quote["snapshotRef"].clone()).map_err(|_| bad())?;
    let exact_out = quote["kind"] == "EXACT_OUT";
    if exact_out && evidence["targetOutput"] != quote["buyAmount"] {
        return Err(bad());
    }
    let valuation = &evidence["tokenValuation"];
    let unpriced =
        valuation.is_null() && !solana_fee_uses_native_units(cost_token(context, exact_out));
    let fee = if unpriced {
        if applied {
            return Err(bad());
        }
        audited_solana_fee(
            evidence, context, plan_hash, input, output, exact_out, &snapshot,
        )?
    } else {
        audited_solana_cost(
            evidence, context, plan_hash, input, output, exact_out, &snapshot,
        )?
    };
    if !valuation.is_null() && !valuation_matches(ranking, valuation) {
        return Err(bad());
    }
    let costs = &mut quote["costs"];
    costs["scope"] = "SELECTED_SOLANA_PREPARED_MESSAGE".into();
    costs["chainFeeCompleteness"] = ranking["chainFeeCompleteness"].clone();
    costs["nativeUnit"] = "LAMPORTS".into();
    costs["networkFeeNative"] = evidence["feeAtoms"].clone();
    costs["retainedRentDepositNative"] = evidence["retainedRentNative"].clone();
    costs["selectedPlanHash"] = plan_hash.into();
    costs["quoteRankingApplied"] = applied.into();
    costs["completeQuoteCosts"] = false.into();
    costs["tokenValuationStatus"] = if unpriced {
        "UNAVAILABLE"
    } else if valuation.is_null() {
        "NATIVE_UNIT_IDENTITY"
    } else {
        "AUTHORIZED_SAME_BANK_ORACLE_RATIO"
    }
    .into();
    costs["sourceEvidence"] = evidence.clone();
    if applied {
        let score = fee_adjusted_objective(if exact_out { input } else { output }, &fee, exact_out);
        let comparison = audit_solana_alternatives(ranking, context, &snapshot, exact_out, &score)?;
        let objective = score.to_string();
        if ranking["optimizer"]["selected_cost_token_units"] != fee.to_string()
            || ranking["optimizer"]["signed_objective_token_units"] != objective
        {
            return Err(bad());
        }
        costs["rankingObjective"] = json!({"token":cost_token(context, exact_out),"signedAmountAtoms":objective,
            "feeAtoms":fee,"chainFeeCompleteness":costs["chainFeeCompleteness"]});
        return Ok(comparison);
    }
    Ok(None)
}

fn assess_evm_execution(
    response: &Value,
    binding: &str,
    context: &Context,
    input: &Amount,
    output: &Amount,
    exact_out: bool,
) -> Result<CandidateCost> {
    let price = audited_cost(response, binding, context, input, output, exact_out)?;
    if response["outcome"]["execution"]["status"] == "REVERT" {
        if response["verification"]["success"] != false
            || response["outcome"]["matches_plan"] != false
            || response["outcome"]["actual_input_consumed"] != "0"
            || response["outcome"]["actual_buy_amount"] != "0"
        {
            return Err(err("CANDIDATE_COST_MEASUREMENT"));
        }
        return Ok(CandidateCost::ExecutionRejected);
    }
    if response["outcome"]["execution"]["status"] == "SUCCESS"
        && response["outcome"]["matches_plan"] == false
    {
        // Execution was observed, but it settled a different transaction
        // outcome. The gross-only fallback must exclude this candidate too.
        if response["verification"]["success"] != false
            || response["outcome"]["actual_input_consumed"]
                .as_str()
                .and_then(|amount| amount.parse::<Amount>().ok())
                .is_none()
            || response["outcome"]["actual_buy_amount"]
                .as_str()
                .and_then(|amount| amount.parse::<Amount>().ok())
                .is_none()
        {
            return Err(err("CANDIDATE_COST_MEASUREMENT"));
        }
        return Ok(CandidateCost::ExecutionRejected);
    }
    Ok(price.into())
}

fn audited_cost(
    response: &Value,
    binding: &str,
    context: &Context,
    input: &Amount,
    output: &Amount,
    exact_out: bool,
) -> Result<Option<Amount>> {
    if response["bindingHash"] != binding
        || response["transaction"]["from"] != context.caller
        || response["transaction"]["chain_key"] != context.chain_key
    {
        return Err(err("CANDIDATE_COST_BINDING"));
    }
    if response["verification"]["success"] != true {
        return Ok(None);
    }
    if response["outcome"]["actual_input_consumed"] != input.to_string()
        || response["outcome"]["actual_buy_amount"] != output.to_string()
        || response["costs"]["balanceReconciliation"]["status"] != "MATCHED"
        || response["costs"]["bindingHash"] != binding
        || (response["costs"]["chainFeeCompleteness"] != "LOCAL_EVM_ONLY"
            && !(context.chain_key == "evm:42161"
                && response["costs"]["chainFeeCompleteness"] == crate::arbitrum_fee::SCOPE))
    {
        return Err(err("CANDIDATE_COST_MEASUREMENT"));
    }
    audit_native_funding(response, binding, context, input)?;
    let economics = &response["costs"]["transactionEconomics"];
    let (debit, basis) = if context.chain_key == "evm:42161" {
        let Some(estimated) = crate::arbitrum_fee::audited_debit(response)? else {
            // Local balance reconciliation alone cannot establish the poster fee.
            return Ok(None);
        };
        (Value::String(estimated.to_string()), crate::transaction_economics::ARBITRUM_COST_BASIS)
    } else {
        (response["costs"]["payerNetNativeDebit"].clone(), "SOURCE_AUDITED_PAYER_NET_NATIVE_DEBIT")
    };
    if economics.is_null() {
        return Ok(None);
    }
    if economics["bindingHash"] != binding
        || economics["recipient"] != context.recipient
        || economics["payerNetNativeDebit"] != debit
        || economics["actualInput"] != input.to_string()
        || economics["actualOutput"] != output.to_string()
        || economics["costBasis"] != basis
    {
        return Err(err("CANDIDATE_COST_VALUATION_BINDING"));
    }
    // Fee conversion can remain valid when the signed net objective is negative
    // or 257 bits wide. The optimizer compares it without clamping/overflow.
    economics[if exact_out {
        "sellTokenFee"
    } else {
        "buyTokenFee"
    }]
    .as_str()
    .map(str::parse)
    .transpose()
}

fn audit_native_funding(
    response: &Value,
    binding: &str,
    context: &Context,
    input: &Amount,
) -> Result<()> {
    let invalid = || err("CANDIDATE_COST_NATIVE_FUNDING");
    let parse = |value: &Value| -> Result<Amount> {
        value
            .as_str()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())
    };
    let costs = &response["costs"];
    let funding = &costs["nativeFunding"];
    if funding["bindingHash"] != binding
        || funding["payer"] != context.caller
        || funding["additionalNativeRequired"] != "0"
    {
        return Err(invalid());
    }
    let balance = parse(&funding["sourceBalanceNative"])?;
    let minimum = parse(&funding["minimumOpeningBalanceNative"])?;
    let total = parse(&funding["totalNetDebitNative"])?;
    let fee = parse(&costs["payerNetNativeDebit"])?;
    let reserve = parse(&costs["maxExecutionReserveNative"])?;
    let value = parse(&response["transaction"]["value"])?;
    let (principal, value_reserve) = match funding["scope"].as_str() {
        Some("DECLARED_ZERO_VALUE_EVM_OPERATIONS") if value == Amount::zero() => {
            (Amount::zero(), value)
        }
        Some("DECLARED_NATIVE_VALUE_EVM_OPERATIONS")
            if value != Amount::zero()
                && context.sell_token == xone_domain::singleton::ZERO_ADDRESS
                && funding["transactionValueReservedNative"]
                    == response["transaction"]["value"]
                && funding["swapPrincipalNative"] == input.to_string()
                && funding["networkFeeDebitNative"] == costs["payerNetNativeDebit"]
                && input <= &value =>
        {
            (input.clone(), value)
        }
        Some("DECLARED_WRAP_AND_SWAP" | "DECLARED_WRAP_APPROVAL_AND_SWAP")
            if value == Amount::zero()
                && funding["networkFeeDebitNative"] == costs["payerNetNativeDebit"] =>
        {
            let wrap = &response["outcome"]["wrap"];
            let principal = parse(&funding["wrappedPrincipalNative"])?;
            let opening_tokens = parse(&wrap["token_before"])?;
            if principal == Amount::zero()
                || &opening_tokens.0 + &principal.0 != input.0
                || wrap["token_after"] != input.to_string()
                || wrap["transaction"]["value"] != funding["wrappedPrincipalNative"]
                || wrap["payer_before"] != funding["sourceBalanceNative"]
            {
                return Err(invalid());
            }
            (principal.clone(), principal)
        }
        _ => return Err(invalid()),
    };
    if balance < minimum
        || minimum < total
        || minimum.0 < reserve.0 + value_reserve.0
        || total.0 != fee.0 + principal.0
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn grid_position_follows_the_ordered_plan_after_promotion() {
        let (api, _, in_id, out_id) = crate::cache_gc::tests::populated().await;
        let input = Selection::ExactIn(api.cache.lock().unwrap()[&in_id].clone());
        let output = Selection::ExactOut(api.exact_out_cache.lock().unwrap()[&out_id].clone());
        for selected in [input, output] {
            let exact_out = matches!(selected, Selection::ExactOut(_));
            let mut quote = selected.response().clone();
            let edges = if exact_out {
                quote["routes"][0]["edges"].clone()
            } else {
                quote["routes"][0]["path"]["edges"].clone()
            };
            let choice = json!({
                "scope": SHARED_GROSS_SCOPE, "kind": "SHARED_DAG",
                "steps": [{"edges": edges}], "input": quote["consumedIn"],
                "output": quote["grossBuyAmount"], "minBuyAmount": quote["minBuyAmount"],
                "maxSellAmount": quote["maxSellAmount"], "candidateHash": "shared",
            });
            quote["quality"]["allocationSearch"]["offGridEvaluations"] = 1.into();
            quote["quality"]["allocationSearch"]["selectedOutsideGrid"] = true.into();
            let mut shared = quote.clone();
            apply_shared_selection(&selected, &mut shared, &choice, &Value::Null, exact_out).unwrap();
            let quality = &mut shared["quality"];
            assert!(quality["allocationSearch"].get("selectedOutsideGrid").is_none());
            assert_eq!(quality["allocationSearch"]["offGridEvaluations"], 1);
            assert_eq!(quality["orderedExecution"]["selectedOutsideGrid"], true);
            crate::quote_verification::mark_shared_basis(quality).unwrap();
            assert_eq!(quality["sharedBasis"]["selectedOutsideGrid"], true);
            assert_eq!(quality["orderedExecutionAvailable"], false);

            // An independently verified single route is always on the grid,
            // even when the primary ordered proposal came from refinement.
            let score = SharedObjective::new(
                serde_json::from_value(quote["consumedIn"].clone()).unwrap(),
                serde_json::from_value(quote["grossBuyAmount"].clone()).unwrap(),
                &Amount::zero(), exact_out,
            );
            quote["planHash"] = "primary".into();
            let replacement = PreferredOrdered { selection: Arc::new(selected), fee: None, score };
            replacement.promote(&mut quote, &Amount::zero()).unwrap();
            assert_eq!(quote["quality"]["primaryOrderedPlan"]["selectedOutsideGrid"], true);
            assert_eq!(quote["quality"]["allocationSearch"]["selectedOutsideGrid"], false);
        }
    }

    #[test]
    fn gross_ordered_alternatives_keep_the_best_bounded_amounts_in_both_directions() {
        for exact_out in [false, true] {
            let mut candidates = GrossOrderedCandidates::new();
            let fixed = Amount(100u32.into());
            for raw in [50u32, 30, 10, 70, 50, 90] {
                let amount = Amount(raw.into());
                let (input, output) = if exact_out { (&amount, &fixed) } else { (&fixed, &amount) };
                candidates.consider(&raw, input, output, exact_out, |retained| *retained == raw);
            }
            let retained: Vec<_> = candidates.ranked.into_iter().map(|(_, raw)| raw).collect();
            assert_eq!(retained, if exact_out { vec![10, 30, 50] } else { vec![90, 70, 50] });
            assert_eq!(candidates.comparable_count, 5);
        }
    }

    #[test]
    fn verified_execution_order_preserves_the_ordered_candidate_and_lower_ranked_fallbacks() {
        for exact_out in [false, true] {
            let score = |raw: u32, fee: u32| {
                let raw = Amount(raw.into());
                let constant = Amount(100u32.into());
                let (input, output) = if exact_out { (raw, constant) } else { (constant, raw) };
                SharedObjective::new(input, output, &Amount(fee.into()), exact_out)
            };
            let ordinary = score(200, 10);
            let rows = if exact_out {
                [("lower", 205, 12), ("omitted", 210, 12), ("next", 191, 11), ("best", 190, 10)]
            } else {
                [("lower", 198, 11), ("omitted", 190, 11), ("next", 217, 20), ("best", 220, 20)]
            };
            let mut comparison = SharedComparisonResult::default();
            for (name, raw, fee) in rows {
                let value = score(raw, fee);
                let outranks_ordered = value.compare(&ordinary, exact_out).is_gt();
                let rank = comparison.rank(&value, exact_out);
                if rank < 3 {
                    comparison.retain(rank, 3, PreferredShared {
                        score: value,
                        outranks_ordered,
                        choice: json!({"candidateHash": name}),
                        execution: Value::Null,
                    });
                }
            }
            assert_eq!(comparison.comparable_count, 4);
            let order: Vec<_> = comparison.verification_preference().into_iter().map(|candidate| {
                candidate.map_or("ordered", |shared| shared.candidate_hash().as_str().unwrap())
            }).collect();
            assert_eq!(order, ["best", "next", "ordered", "lower"]);
        }
    }

    #[test]
    fn verified_shared_gross_fallback_follows_fee_ranked_execution() {
        let shared = |name: &str, outranks_ordered: bool| {
            let amount = Amount(100u32.into());
            PreferredShared {
                score: SharedObjective::new(amount.clone(), amount, &Amount::zero(), false),
                outranks_ordered,
                choice: json!({"candidateHash": name}),
                execution: Value::Null,
            }
        };
        let mut comparison = SharedComparisonResult::default();
        comparison.observe_fee_status("reverted", "SHARED_EXECUTION_REJECTED", None);
        comparison.observe_fee_status("valuation", "SHARED_DAG_VALUATION_UNAVAILABLE", None);
        comparison.observe_fee_status("budget", "SIMULATION_BUDGET_EXHAUSTED", None);
        comparison.observe_fee_status("unknown", "SHARED_PREFIX_EXECUTION_UNAVAILABLE", None);
        for (name, reason) in [
            ("attempt-timeout", "SIMULATION_ATTEMPT_DEADLINE"),
            ("worker-deadline", "SIMULATION_DEADLINE"),
            ("worker-busy", "SIMULATION_BUSY"),
            ("wrong-factory", "EXECUTION_FACTORY_MISMATCH"),
        ] {
            comparison.observe_fee_status(name, "SHARED_PREFIX_EXECUTION_UNAVAILABLE", Some(reason));
        }
        assert_eq!(comparison.rejected, BTreeSet::from(["reverted".into(), "wrong-factory".into()]));
        assert_eq!(comparison.unpriced, BTreeSet::from([
            "attempt-timeout".into(), "budget".into(), "valuation".into(),
            "worker-busy".into(), "worker-deadline".into(),
        ]));
        assert!(comparison.valuation_incomplete);
        comparison.ranked = vec![shared("best", true), shared("lower", false)];
        comparison.gross_fallback.push(shared("valuation", true));
        let ordered = OrderedComparison::default();
        for exact_out in [false, true] {
            let order = comparison.verification_candidates(&ordered, true, exact_out)
                .into_iter()
                .map(|candidate| match candidate {
                    VerificationCandidate::Primary => "ordered",
                    VerificationCandidate::Shared(c) => c.candidate_hash().as_str().unwrap(),
                    VerificationCandidate::GrossFallback(c) => c.candidate_hash().as_str().unwrap(),
                    VerificationCandidate::Ordered(_) | VerificationCandidate::GrossOrdered(_) => unreachable!(),
                })
                .collect::<Vec<_>>();
            assert_eq!(order, ["best", "ordered", "lower", "valuation"]);
        }
    }

    #[test]
    fn gross_fallback_reserves_one_slot_only_when_a_candidate_is_ready() {
        for limit in [MAX_VERIFIED_ORDERED_FALLBACKS, crate::quote_verification::MAX_VERIFIED_SHARED_EXECUTIONS] {
            assert_eq!(gross_fallback_slots(limit, limit, true), 1);
            assert_eq!(gross_fallback_slots(limit, limit, false), 0);
            let mut fee_ranked = (1..=limit).collect::<Vec<_>>();
            let mut gross = Vec::new();
            retain_fee_and_gross_candidates(&mut fee_ranked, &mut gross, limit);
            assert_eq!(fee_ranked.len(), limit);

            gross.extend([limit + 1, limit + 2]);
            retain_fee_and_gross_candidates(&mut fee_ranked, &mut gross, limit);
            assert_eq!(fee_ranked, (1..limit).collect::<Vec<_>>());
            assert_eq!(gross, [limit + 1]);
        }
        let mut fee_ranked = vec!["first"];
        let mut gross = vec!["alternative", "second alternative", "lower"];
        retain_fee_and_gross_candidates(&mut fee_ranked, &mut gross, 3);
        assert_eq!(fee_ranked, ["first"]);
        assert_eq!(gross, ["alternative", "second alternative"]);
    }

    #[test]
    fn shared_pair_requires_equal_supported_bounds_and_two_free_slots() {
        let quality = json!({
            "sharedSuffix":{"candidateHash":"suffix","candidate":{"sellAmount":"90","buyAmount":"100"}},
            "sharedPrefix":{"candidateHash":"prefix","candidate":{"sellAmount":"90","buyAmount":"100"}},
            "sharedDag":{"candidateHash":"dag","candidate":{"sellAmount":"91","buyAmount":"99"}}
        });
        for exact_out in [false, true] {
            let mut queue = shared_fee_order(&quality, exact_out, |_| true).unwrap();
            let slots = Arc::new(Semaphore::new(2));
            let deadline = Instant::now() + Duration::from_secs(10);
            assert!(reserve_shared_pair(&queue, exact_out, 1, deadline, &slots, || true).is_none());
            assert!(reserve_shared_pair(&queue, exact_out, 2, Instant::now(), &slots, || true).is_none());
            assert!(reserve_shared_pair(&queue[1..], exact_out, 2, deadline, &slots, || true).is_none());
            assert!(queue[1].optimistic.compare(&queue[2].optimistic, exact_out).is_gt());

            let competing = slots.try_acquire().unwrap();
            assert!(reserve_shared_pair(&queue, exact_out, 2, deadline, &slots, || true).is_none());
            assert_eq!(slots.available_permits(), 1);
            drop(competing);
            let (first, second) = reserve_shared_pair(&queue, exact_out, 2, deadline, &slots, || true).unwrap();
            assert!(slots.try_acquire().is_err());
            drop(second);
            assert_eq!(slots.available_permits(), 1);
            drop(first);
            assert_eq!(slots.available_permits(), 2);
            queue[1].supported = false;
            assert!(reserve_shared_pair(&queue, exact_out, 2, deadline, &slots, || true).is_none());
        }
    }

    #[test]
    fn rejected_shared_preflight_never_reserves_slots() {
        let quality = json!({
            "sharedSuffix":{"candidateHash":"suffix","candidate":{"sellAmount":"90","buyAmount":"100"}},
            "sharedPrefix":{"candidateHash":"prefix","candidate":{"sellAmount":"90","buyAmount":"100"}}
        });
        let queue = shared_fee_order(&quality, false, |_| true).unwrap();
        let slots = Arc::new(Semaphore::new(2));
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut checked = false;
        let reserved = reserve_shared_pair(&queue, false, 2, deadline, &slots, || {
            checked = true;
            let _competitor = slots.try_acquire_many(2).unwrap();
            false
        });
        assert!(checked && reserved.is_none());
        assert_eq!(slots.available_permits(), 2);
    }

    #[test]
    fn shared_pair_respects_both_request_and_disclosed_attempts() {
        let ranking = json!({"simulationAttempts":2});
        assert_eq!(shared_attempts_remaining(&ranking, true, 1, 3, 5), 2);
        assert_eq!(shared_attempts_remaining(&ranking, true, 2, 3, 5), 1);
        assert_eq!(shared_attempts_remaining(&ranking, true, 1, 4, 5), 1);
        assert_eq!(shared_attempts_remaining(&Value::Null, true, 1, 0, 5), 0);
        assert_eq!(shared_attempts_remaining(&Value::Null, false, 1, 3, 5), 2);
    }

    #[test]
    fn shared_fee_queue_uses_gross_bounds_and_audited_ties_use_realized_amounts() {
        let quality = json!({
            "sharedSuffix":{"candidateHash":"suffix","candidate":{"sellAmount":"90","buyAmount":"100"}},
            "sharedPrefix":{"candidateHash":"prefix","executionSupported":true,"candidate":{"sellAmount":"100","buyAmount":"110"}},
            "sharedDag":{"candidateHash":"dag","executionSupported":false,"candidate":{"sellAmount":"80","buyAmount":"120"}}
        });
        for (exact_out, expected) in [
            (false, ["sharedPrefix", "sharedSuffix", "sharedDag"]),
            (true, ["sharedSuffix", "sharedPrefix", "sharedDag"]),
        ] {
            let order = shared_fee_order(&quality, exact_out, |_| true).unwrap();
            assert_eq!(
                order
                    .into_iter()
                    .map(|candidate| candidate.flow.quality_field())
                    .collect::<Vec<_>>(),
                expected
            );
        }
        let objective = |input: &str, output: &str, fee: &str, exact_out| {
            SharedObjective::new(
                input.parse().unwrap(),
                output.parse().unwrap(),
                &fee.parse().unwrap(),
                exact_out,
            )
        };
        assert!(objective("90", "110", "20", false)
            .compare(&objective("90", "100", "10", false), false)
            .is_gt());
        assert!(objective("90", "110", "20", true)
            .compare(&objective("100", "110", "10", true), true)
            .is_gt());
        assert!(objective("90", "110", "20", true)
            .compare(&objective("90", "109", "20", true), true)
            .is_gt());
        assert!(objective("90", "110", "22", true)
            .compare(&objective("100", "110", "10", true), true)
            .is_lt());
    }

    #[test]
    fn shared_fee_queue_keeps_same_template_candidates_for_net_comparison() {
        let quality = json!({
            "sharedPrefix": {"candidateHash":"primary","candidate":{"sellAmount":"90","buyAmount":"110"}},
            "sharedExecutionCandidates": [
                {"flow":"sharedPrefix","candidateHash":"secondary","candidate":{"sellAmount":"94","buyAmount":"106"}}
            ]
        });
        for exact_out in [false, true] {
            let queue = shared_fee_order(&quality, exact_out, |_| true).unwrap();
            assert_eq!(queue.len(), 2);
            assert_eq!(queue[0].evidence["candidateHash"], "primary");
            assert_eq!(queue[1].evidence["candidateHash"], "secondary");
            assert!(queue[1].supported);
            let score = |candidate: &SharedFeeCandidate<'_>, fee: &str| {
                SharedObjective::new(
                    candidate.optimistic.input.clone(), candidate.optimistic.output.clone(),
                    &fee.parse().unwrap(), exact_out,
                )
            };
            let first = score(&queue[0], "12");
            let second = score(&queue[1], "1");
            assert!(queue[1].optimistic.compare(&first, exact_out).is_gt());
            assert!(second.compare(&first, exact_out).is_gt());
            assert_eq!(crate::shared_candidates::find_evidence(&quality, "sharedPrefix", "secondary"),
                       Some(queue[1].evidence));
            assert!(crate::shared_candidates::find_evidence(&quality, "sharedDag", "secondary").is_none());
        }
    }

    #[test]
    fn slow_candidate_preserves_later_attempt_and_integer_search_time() {
        let start = Instant::now();
        let allocation_cutoff = start + Duration::from_secs(8);
        let timeout = Duration::from_secs(10);
        let cutoff = candidate_fee_cutoff(start, allocation_cutoff, true);
        assert_eq!(cutoff, start + Duration::from_secs(6));
        let first_deadline = fee_attempt_deadline(start, cutoff, timeout, true);
        assert_eq!(first_deadline, start + Duration::from_secs(3));
        let next_deadline = fee_attempt_deadline(first_deadline, cutoff, timeout, false);
        assert_eq!(next_deadline, cutoff);
        assert!(next_deadline < allocation_cutoff);
        assert_eq!(
            fee_attempt_deadline(start, cutoff, Duration::from_secs(1), true),
            start + Duration::from_secs(1)
        );
        assert_eq!(
            fee_attempt_deadline(allocation_cutoff, cutoff, timeout, false),
            cutoff
        );
        let only_candidate = candidate_fee_cutoff(start, allocation_cutoff, false);
        assert_eq!(
            fee_attempt_deadline(start, only_candidate, timeout, false),
            allocation_cutoff
        );
        assert!(retryable_worker_absence("SIMULATION_ATTEMPT_DEADLINE"));
    }

    #[test]
    fn solana_instruction_rejection_binds_snapshot_and_cannot_publish_fees() {
        let (context, _) = record("4");
        let snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let reference = &snapshot.reference;
        let mut evidence = json!({
            "planHash":"plan","snapshotRef":reference,
            "caller":context.caller,"recipient":context.recipient,"sellToken":context.sell_token,"buyToken":context.buy_token,
            "feeBank":{"blockhash":reference.block.hash,"slot":reference.block.number_or_slot},
            "quoteBankCoverage":{"authority":"OWNER_VERSIONED_QUOTE_ACCOUNTS"},
            "rejection":{"reason":"SBF_TRANSACTION_FAILED","instruction":1,"unitsConsumed":27,
                "nativeError":{"InstructionError":[1,{"Custom":17}]},"sourceBankUnchanged":true}
        });
        let seal = |evidence: &mut Value| {
            evidence.as_object_mut().unwrap().remove("bindingHash");
            evidence["bindingHash"] = xone_domain::hash(evidence).unwrap().into();
        };
        seal(&mut evidence);
        assert!(audited_solana_rejection(&evidence, &context, "plan", reference).is_ok());
        assert!(audited_solana_rejection(&evidence, &context, "another plan", reference).is_err());
        evidence["feeAtoms"] = "3".into();
        seal(&mut evidence);
        assert!(audited_solana_rejection(&evidence, &context, "plan", reference).is_err());
    }

    #[test]
    fn only_bound_execution_reverts_reject_candidates() {
        let (context, mut response) = record("4");
        let input: Amount = "12".parse().unwrap();
        let output: Amount = "10".parse().unwrap();
        response["verification"]["success"] = false.into();
        response["outcome"] = json!({"execution":{"status":"HALT"},"matches_plan":false,
            "actual_input_consumed":"0","actual_buy_amount":"0"});
        let assess =
            |v: &Value| assess_evm_execution(v, "binding", &context, &input, &output, false);
        assert!(matches!(
            assess(&response).unwrap(),
            CandidateCost::Unavailable
        ));
        response["outcome"]["execution"]["status"] = "REVERT".into();
        assert!(matches!(
            assess(&response).unwrap(),
            CandidateCost::ExecutionRejected
        ));
        let mut conflicting = response.clone();
        conflicting["bindingHash"] = "another plan".into();
        assert_eq!(
            assess(&conflicting).err().unwrap().0,
            "CANDIDATE_COST_BINDING"
        );
        conflicting = response;
        conflicting["outcome"]["actual_buy_amount"] = "1".into();
        assert_eq!(
            assess(&conflicting).err().unwrap().0,
            "CANDIDATE_COST_MEASUREMENT"
        );
    }

    #[test]
    fn wrapped_sol_cost_audits_the_native_identity_and_selected_plan() {
        use xone_domain::hash;

        let (mut context, _) = record("4");
        context.chain_key = "solana:test".into();
        context.buy_token = xone_domain::pump_amm::WSOL.into();
        let mut snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        snapshot.reference.block.chain_key = context.chain_key.clone();
        let reference = &snapshot.reference;
        let mut evidence = json!({"planHash":"plan","quoteViewId":"view","snapshotRef":reference,
            "caller":context.caller,"recipient":context.recipient,"sellToken":context.sell_token,"buyToken":context.buy_token,
            "feeBank":{"blockhash":reference.block.hash,"slot":reference.block.number_or_slot,"networkFeeLamports":"11"},
            "quoteBankCoverage":{"authority":"OWNER_VERSIONED_QUOTE_ACCOUNTS"},"actualInput":"12","actualOutput":"10",
            "destinationTokenProgram":"TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA","feeAtoms":"11"});
        evidence["bindingHash"] = xone_domain::hash(&evidence).unwrap().into();
        let mut quote = json!({"kind":"EXACT_IN","planHash":"plan","quoteViewId":"view","snapshotRef":reference,
            "routes":[{"path":{"edges":[{}]}}],"costs":{}});
        let ranking = json!({"version":"xone-solana-candidate-execution-costs/1","selectedPlanHash":"plan",
            "selectedExecution":evidence,"candidateExecutions":{"plan":evidence},"costAdjustmentApplied":true,
            "chainFeeCompleteness":"PREPARED_MESSAGE_SBF_NETWORK_FEE",
            "optimizer":{"selected_cost_token_units":"11","signed_objective_token_units":"-1"}});
        let identity = json!({"request_hash":"request","plan_hash":"plan","expires":123});
        let mut priced_identity = identity.clone();
        bind_solana_fee(&mut priced_identity, Some(&ranking)).unwrap();
        assert_eq!(
            priced_identity["solana_fee_binding"]["evidence_hash"],
            evidence["bindingHash"]
        );
        let mut gross_ranking = ranking.clone();
        gross_ranking["costAdjustmentApplied"] = false.into();
        let mut gross_identity = identity.clone();
        bind_solana_fee(&mut gross_identity, Some(&gross_ranking)).unwrap();
        assert_ne!(
            hash(&priced_identity).unwrap(),
            hash(&gross_identity).unwrap()
        );
        assert_ne!(hash(&priced_identity).unwrap(), hash(&identity).unwrap());
        disclose(
            &mut quote,
            &ranking,
            &context,
            "plan",
            &"12".parse().unwrap(),
            &"10".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(
            quote["costs"]["rankingObjective"]["signedAmountAtoms"],
            "-1"
        );
        let mut other = evidence.clone();
        other["destinationTokenProgram"] = "token-2022".into();
        other.as_object_mut().unwrap().remove("bindingHash");
        other["bindingHash"] = xone_domain::hash(&other).unwrap().into();
        let err = audited_solana_cost(
            &other,
            &context,
            "plan",
            &"12".parse().unwrap(),
            &"10".parse().unwrap(),
            false,
            reference,
        )
        .unwrap_err();
        assert_eq!(err.0, "SOLANA_CANDIDATE_COST_BINDING");

        context.buy_token = context.sell_token.clone() + "-non-native";
        let mut unpriced = evidence.clone();
        unpriced["buyToken"] = context.buy_token.clone().into();
        unpriced.as_object_mut().unwrap().remove("bindingHash");
        unpriced["bindingHash"] = hash(&unpriced).unwrap().into();
        gross_ranking["selectedExecution"] = unpriced.clone();
        gross_ranking["candidateExecutions"]["plan"] = unpriced;
        quote["costs"] = json!({});
        disclose(
            &mut quote,
            &gross_ranking,
            &context,
            "plan",
            &"12".parse().unwrap(),
            &"10".parse().unwrap(),
        )
        .unwrap();
        assert_eq!(quote["costs"]["networkFeeNative"], "11");
        assert_eq!(quote["costs"]["tokenValuationStatus"], "UNAVAILABLE");
        assert!(quote["costs"]["rankingObjective"].is_null());
    }

    #[test]
    fn solana_alternatives_compare_one_whole_message_fee_at_the_same_rate() {
        let (mut context, _) = record("4");
        context.chain_key = "solana:test".into();
        let mut snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        snapshot.reference.block.chain_key = context.chain_key.clone();
        let reference = &snapshot.reference;
        let block = &reference.block;
        let at = block.timestamp_ms;
        context.deadline_ms = at + 100;
        let book = "a".repeat(64);
        for exact_out in [false, true] {
            let valuation = json!({"priceBookHash":book,"publicationRevision":3,
                "pricedAtMs":at,"feeTokenAtoms":"5","ratios":{
                    "token":cost_token(&context, exact_out),"tokenAtoms":"3","nativeAtoms":"2",
                    "authority":"CONFIGURED_ORACLE_SIGNER_QUORUM","publicationRevision":3,
                    "priceTimePolicy":"QUOTE_TIME_WITH_FINALIZED_BANK_ANCHOR",
                    "observedAtMs":at,"validUntilMs":at+101,
                    "anchor":{"chain_key":context.chain_key,"genesis_hash":"genesis",
                        "block_number":block.number_or_slot,"block_hash":block.hash,
                        "parent_hash":block.parent_hash,"timestamp_ms":at}}});
            let mut execution = json!({"planHash":"split","snapshotRef":reference,
                "quoteViewId":"view","genesisHash":"genesis","caller":context.caller,
                "recipient":context.recipient,"sellToken":context.sell_token,"buyToken":context.buy_token,
                "feeBank":{"blockhash":block.hash,"slot":block.number_or_slot,"networkFeeLamports":"3"},
                "quoteBankCoverage":{"authority":"OWNER_VERSIONED_QUOTE_ACCOUNTS"},
                "actualInput":"100","actualOutput":"100","targetOutput":exact_out.then_some("100"),
                "feeAtoms":"3","tokenValuation":valuation});
            let mut winner = execution.clone();
            winner["planHash"] = "winner".into();
            winner["routeIntermediateBalancesReconciled"] = true.into();
            winner["routePathEnds"] = json!([1,2]);
            winner["routeLegs"] = json!([
                {"sellToken":context.sell_token,"buyToken":context.buy_token,"input":"40","output":"40"},
                {"sellToken":context.sell_token,"buyToken":context.buy_token,"input":"60","output":"60"}
            ]);
            winner["bindingHash"] = xone_domain::hash(&winner).unwrap().into();
            let audit = |mut row: Value| {
                row["bindingHash"] = xone_domain::hash(&row).unwrap().into();
                let ranking = json!({"priceBookHash":book,"publicationRevision":3,
                    "selectedExecution":winner,
                    "candidateExecutions":{"winner":winner,"split":row}});
                let score = BigInt::from(if exact_out { 105 } else { 95 });
                audit_solana_alternatives(&ranking, &context, reference, exact_out, &score)
            };
            let same = audit(execution.clone()).unwrap().unwrap();
            assert_eq!(same["improvementAtoms"], "0");
            assert_eq!(same["singleObjectiveAtoms"], if exact_out { "105" } else { "95" });
            let mut more_expensive = execution.clone();
            more_expensive["feeAtoms"] = "4".into();
            more_expensive["feeBank"]["networkFeeLamports"] = "4".into();
            more_expensive["tokenValuation"]["feeTokenAtoms"] = "6".into();
            assert_eq!(audit(more_expensive).unwrap().unwrap()["improvementAtoms"], "1");
            let mut rejected = execution.clone();
            for key in ["actualInput", "actualOutput", "feeAtoms", "tokenValuation"] {
                rejected.as_object_mut().unwrap().remove(key);
            }
            rejected["rejection"] = json!({"reason":"SBF_AMOUNT_MISMATCH",
                "sourceBankUnchanged":true,"observedInput":"100","observedOutput":"99","routeMismatch":false});
            assert!(audit(rejected.clone()).unwrap().is_none());
            rejected["rejection"]["reason"] = "UNKNOWN".into();
            assert!(audit(rejected).is_err());
            if exact_out {
                let mut surplus = execution.clone();
                surplus["actualOutput"] = "101".into();
                assert!(audit(surplus.clone()).is_ok());
                surplus["routeLegs"] = json!([{}, {}]);
                surplus["routeIntermediateBalancesReconciled"] = true.into();
                assert!(audit(surplus).is_err());
            }
            for (path, value) in [
                ("/tokenValuation/pricedAtMs", json!(at + 1)),
                ("/tokenValuation/ratios/nativeAtoms", json!("3")),
                ("/tokenValuation/priceBookHash", json!("b".repeat(64))),
                ("/feeBank/networkFeeLamports", json!("4")),
                ("/quoteViewId", json!("other")),
                (if exact_out { "/targetOutput" } else { "/actualInput" }, json!("98")),
                ("/actualOutput", json!("0")),
            ] {
                let mut changed = execution.clone();
                *changed.pointer_mut(path).unwrap() = value;
                assert!(audit(changed).is_err(), "{path}");
            }
            if exact_out {
                execution["actualInput"] = "99".into();
            } else {
                execution["actualOutput"] = "101".into();
            }
            assert!(audit(execution).is_err());
        }
    }

    pub(super) fn record(fee: &str) -> (Context, Value) {
        let context = Context {
            chain_key: "evm:31337".into(),
            caller: "caller".into(),
            recipient: "recipient".into(),
            sell_token: "sell".into(),
            buy_token: "buy".into(),
            slippage_bps: 50,
            deadline_ms: 123,
        };
        let response = json!({"bindingHash":"binding","transaction":{"from":"caller","chain_key":"evm:31337","value":"0"},
            "verification":{"success":true},"outcome":{"actual_input_consumed":"12","actual_buy_amount":"10"},
            "costs":{"bindingHash":"binding","chainFeeCompleteness":"LOCAL_EVM_ONLY","balanceReconciliation":{"status":"MATCHED"},"payerNetNativeDebit":"3","maxExecutionReserveNative":"30",
                "nativeFunding":{"scope":"DECLARED_ZERO_VALUE_EVM_OPERATIONS","bindingHash":"binding","payer":"caller","sourceBalanceNative":"100","minimumOpeningBalanceNative":"30","totalNetDebitNative":"3","additionalNativeRequired":"0"},
                "transactionEconomics":{"bindingHash":"binding","recipient":"recipient","payerNetNativeDebit":"3","actualInput":"12","actualOutput":"10","costBasis":"SOURCE_AUDITED_PAYER_NET_NATIVE_DEBIT","buyTokenFee":fee,"sellTokenFee":fee}}});
        (context, response)
    }

    #[test]
    fn gross_shared_selection_requires_the_bound_settlement_without_price_atoms() {
        let (context, mut response) = record("4");
        response["costs"]["transactionEconomics"] = Value::Null;
        for exact_out in [false, true] {
            let mut choice = json!({
                "scope": SHARED_GROSS_SCOPE, "bindingHash":"binding", "input":"12", "output":"10",
                "maxSellAmount":if exact_out { "13" } else { "12" },
                "minBuyAmount":if exact_out { "10" } else { "9" },
                "objectiveAtoms":if exact_out { "12" } else { "10" },
            });
            let mut replay = response.clone();
            if exact_out {
                replay["outcome"]["unused_input_budget"] = "1".into();
            }
            recheck_execution_selection(&choice, &replay, &context, exact_out).unwrap();
            choice["feeAtoms"] = "0".into();
            assert!(recheck_execution_selection(&choice, &replay, &context, exact_out).is_err());
            choice["feeAtoms"] = Value::Null;
            replay["outcome"]["actual_buy_amount"] = "11".into();
            assert!(recheck_execution_selection(&choice, &replay, &context, exact_out).is_err());
            replay["outcome"]["actual_buy_amount"] = "10".into();
            replay["verification"]["success"] = false.into();
            assert!(recheck_execution_selection(&choice, &replay, &context, exact_out).is_err());
        }
    }

    #[test]
    fn execution_selection_rejects_changed_fees_or_objective() {
        let (context, mut response) = record("4");
        response["costs"]["gasNative"] = "5".into();
        response["costs"]["transactionEconomics"]["priceBookHash"] = "prices".into();
        response["costs"]["transactionEconomics"]["publicationRevision"] = 1.into();
        for (exact_out, objective) in [(false, "6"), (true, "16")] {
            response["outcome"]["unused_input_budget"] =
                if exact_out { "1".into() } else { Value::Null };
            let choice = json!({
                "scope":SHARED_ONLY_FEE_SCOPE,
                "bindingHash":"binding", "input":"12", "output":"10",
                "maxSellAmount":if exact_out { "13" } else { "12" },
                "minBuyAmount":if exact_out { "10" } else { "9" },
                "feeAtoms":"4", "objectiveAtoms":objective, "executionFeeNative":"5",
                "payerNetNativeDebit":"3", "priceBookHash":"prices", "publicationRevision":1,
            });
            recheck_execution_selection(&choice, &response, &context, exact_out).unwrap();
            let mut stale_prices = response.clone();
            stale_prices["costs"]["transactionEconomics"]["publicationRevision"] = 2.into();
            assert_eq!(
                recheck_execution_selection(&choice, &stale_prices, &context, exact_out).unwrap_err().0,
                "NATIVE_VALUATION_QUOTE_PRICE_CHANGED"
            );
            let mut changed_choice = choice.clone();
            changed_choice["maxSellAmount"] = "14".into();
            assert_eq!(
                recheck_execution_selection(&changed_choice, &response, &context, exact_out)
                    .unwrap_err()
                    .0,
                "EXECUTION_SELECTION_HASH_MISMATCH"
            );
            let mut changed = response.clone();
            changed["costs"]["gasNative"] = "6".into();
            assert_eq!(
                recheck_execution_selection(&choice, &changed, &context, exact_out)
                    .unwrap_err()
                    .0,
                "EXECUTION_SELECTION_HASH_MISMATCH"
            );
            // A rounded token fee may stay the same when the native debit changes.
            let mut changed = response.clone();
            changed["costs"]["payerNetNativeDebit"] = "4".into();
            changed["costs"]["nativeFunding"]["totalNetDebitNative"] = "4".into();
            changed["costs"]["transactionEconomics"]["payerNetNativeDebit"] = "4".into();
            assert!(audited_cost(
                &changed,
                "binding",
                &context,
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
                exact_out
            )
            .is_ok());
            assert_eq!(
                recheck_execution_selection(&choice, &changed, &context, exact_out)
                    .unwrap_err()
                    .0,
                "EXECUTION_SELECTION_HASH_MISMATCH"
            );
            let mut changed_choice = choice.clone();
            changed_choice["objectiveAtoms"] = "0".into();
            assert!(
                recheck_execution_selection(&changed_choice, &response, &context, exact_out)
                    .is_err()
            );
            let mut changed = response.clone();
            changed["costs"]["transactionEconomics"]["publicationRevision"] = 2.into();
            assert_eq!(
                recheck_execution_selection(&choice, &changed, &context, exact_out)
                    .unwrap_err()
                    .0,
                "NATIVE_VALUATION_QUOTE_PRICE_CHANGED"
            );
        }
    }
    #[test]
    fn candidate_execution_costs_reject_cross_plan_amount_recipient_and_fee_audits() {
        let (context, response) = record("4");
        let input = "12".parse().unwrap();
        let output = "10".parse().unwrap();
        for exact in [false, true] {
            assert_eq!(
                audited_cost(&response, "binding", &context, &input, &output, exact).unwrap(),
                Some("4".parse().unwrap())
            );
            for pointer in [
                "/bindingHash",
                "/transaction/from",
                "/transaction/chain_key",
                "/outcome/actual_input_consumed",
                "/outcome/actual_buy_amount",
                "/costs/bindingHash",
                "/costs/chainFeeCompleteness",
                "/costs/balanceReconciliation/status",
                "/costs/nativeFunding/bindingHash",
                "/costs/nativeFunding/payer",
                "/costs/nativeFunding/additionalNativeRequired",
                "/costs/transactionEconomics/bindingHash",
                "/costs/transactionEconomics/recipient",
                "/costs/transactionEconomics/payerNetNativeDebit",
                "/costs/transactionEconomics/actualInput",
                "/costs/transactionEconomics/actualOutput",
                "/costs/transactionEconomics/costBasis",
            ] {
                let mut bad = response.clone();
                *bad.pointer_mut(pointer).unwrap() = "changed".into();
                assert!(
                    audited_cost(&bad, "binding", &context, &input, &output, exact).is_err(),
                    "{pointer}"
                );
            }
        }
    }
    #[test]
    fn candidate_native_funding_binds_principal_and_rejects_underfunding() {
        let input = "12".parse().unwrap();
        let output = "10".parse().unwrap();
        for wrapped in [false, true] {
            let (mut context, mut response) = record("4");
            let funding = &mut response["costs"]["nativeFunding"];
            funding["minimumOpeningBalanceNative"] = if wrapped { "42" } else { "50" }.into();
            funding["totalNetDebitNative"] = "15".into();
            funding["networkFeeDebitNative"] = "3".into();
            if wrapped {
                funding["scope"] = "DECLARED_WRAP_AND_SWAP".into();
                funding["minimumOpeningBalanceNative"] = "41".into();
                funding["totalNetDebitNative"] = "14".into();
                funding["wrappedPrincipalNative"] = "11".into();
                response["outcome"]["wrap"] = json!({"token_before":"1","token_after":"12",
                    "transaction":{"value":"11"},"payer_before":"100"});
            } else {
                funding["scope"] = "DECLARED_NATIVE_VALUE_EVM_OPERATIONS".into();
                funding["transactionValueReservedNative"] = "20".into();
                funding["swapPrincipalNative"] = "12".into();
                response["transaction"]["value"] = "20".into();
                context.sell_token = xone_domain::singleton::ZERO_ADDRESS.into();
            }
            assert_eq!(
                audited_cost(&response, "binding", &context, &input, &output, true).unwrap(),
                Some("4".parse().unwrap())
            );
            for (field, wrong) in [
                ("sourceBalanceNative", "1"),
                ("minimumOpeningBalanceNative", "40"),
                ("totalNetDebitNative", "3"),
                ("networkFeeDebitNative", "15"),
                (
                    if wrapped {
                        "wrappedPrincipalNative"
                    } else {
                        "swapPrincipalNative"
                    },
                    "10",
                ),
            ] {
                let mut changed = response.clone();
                changed["costs"]["nativeFunding"][field] = wrong.into();
                assert_eq!(
                    audited_cost(&changed, "binding", &context, &input, &output, true)
                        .unwrap_err()
                        .0,
                    "CANDIDATE_COST_NATIVE_FUNDING",
                    "{field}"
                );
            }
        }
    }
    #[test]
    fn candidate_costs_preserve_negative_and_wide_objectives_and_unknown_execution() {
        let (context, mut response) = record("20");
        let input = "12".parse().unwrap();
        let output = "10".parse().unwrap();
        response["costs"]["transactionEconomics"]["feeAdjustedBuyAmount"] = Value::Null;
        response["costs"]["transactionEconomics"]["buyUnavailableReason"] =
            "NETWORK_FEE_EXCEEDS_GROSS_OUTPUT".into();
        assert_eq!(
            audited_cost(&response, "binding", &context, &input, &output, false).unwrap(),
            Some("20".parse().unwrap())
        );
        let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        response["costs"]["transactionEconomics"]["sellTokenFee"] = max.into();
        assert_eq!(
            audited_cost(&response, "binding", &context, &input, &output, true).unwrap(),
            Some(max.parse().unwrap())
        );
        response["costs"]["transactionEconomics"]["buyTokenFee"] = Value::Null;
        assert!(
            audited_cost(&response, "binding", &context, &input, &output, false)
                .unwrap()
                .is_none()
        );
        response["verification"]["success"] = false.into();
        assert!(
            audited_cost(&response, "binding", &context, &input, &output, true)
                .unwrap()
                .is_none()
        );
    }
    fn disclosure_record(exact: bool, fee: &str) -> (Context, Value, Value) {
        let (context, mut execution) = record(fee);
        execution["quoteKind"] = if exact { "EXACT_OUT" } else { "EXACT_IN" }.into();
        execution["bundleHash"] = "bundle".into();
        execution["workerHash"] = "worker".into();
        let c = &mut execution["costs"];
        c["scope"] = "DECLARED_LOCAL_EVM_TRANSACTION".into();
        c["authority"] = "PROVIDED_LOCAL_STATE".into();
        c["gasUnits"] = "42".into();
        c["gasNative"] = "3".into();
        c["nativeKnownSubtotal"] = "3".into();
        c["totalNativeEstimate"] = Value::Null;
        c["netBuyAmountEstimate"] = Value::Null;
        c["netSellAmountEstimate"] = Value::Null;
        c["deductedFromQuoteOutput"] = false.into();
        c["feeBreakdown"] = json!([{"kind":"EVM_EXECUTION","amountNative":"3"}]);
        let amount = if exact { "12" } else { "10" }.parse().unwrap();
        let score = fee_adjusted_objective(&amount, &fee.parse().unwrap(), exact).to_string();
        let ranking = json!({"selectedPlanHash":"plan","selectedExecution":execution,
            "candidateExecutions":{"plan":execution},"costAdjustmentApplied":true,
            "optimizer":{"selected_cost_token_units":fee,"signed_objective_token_units":score}});
        let quote = json!({"kind":if exact {"EXACT_OUT"} else {"EXACT_IN"},"planHash":"plan",
            "quoteViewId":"view","snapshotRef":{"block":"source"},
            "costs":crate::cost_fallback::costs(&"7".parse().unwrap())});
        (context, ranking, quote)
    }

    fn arbitrum_execution(exact_out: bool, expensive: bool) -> (Context, Value, Amount, Amount) {
        let (mut context, mut execution) = record("3");
        context.chain_key = "evm:42161".into();
        context.caller = format!("0x{}", "11".repeat(20));
        execution["transaction"]["from"] = context.caller.clone().into();
        execution["transaction"]["data"] = if expensive { "0xabcdef01" } else { "0x12345678" }.into();
        execution["costs"]["nativeFunding"]["payer"] = context.caller.clone().into();
        let input = Amount((if expensive && exact_out { 10u32 } else { 12 }).into());
        let output = Amount((if expensive && !exact_out { 12u32 } else { 10 }).into());
        execution["outcome"]["actual_input_consumed"] = json!(input);
        execution["outcome"]["actual_buy_amount"] = json!(output);
        crate::arbitrum_fee::attach_test_estimate(&mut execution, if expensive { 6 } else { 1 });
        // A one-to-one token price fixes both costs in the specified side.
        let debit = execution["costs"]["estimatedPayerNetNativeDebit"].clone();
        let economics = &mut execution["costs"]["transactionEconomics"];
        economics["costBasis"] = crate::transaction_economics::ARBITRUM_COST_BASIS.into();
        economics["payerNetNativeDebit"] = debit.clone();
        economics["actualInput"] = json!(input);
        economics["actualOutput"] = json!(output);
        economics["priceBookHash"] = "prices".into();
        economics["buyTokenFee"] = debit.clone();
        economics["sellTokenFee"] = debit;
        (context, execution, input, output)
    }

    #[test]
    fn arbitrum_data_fee_reverses_both_amount_orders_and_binds_replay() {
        for exact_out in [false, true] {
            let scores = [true, false].map(|expensive| {
                let (context, execution, input, output) = arbitrum_execution(exact_out, expensive);
                let assessment = assess_evm_execution(
                    &execution, "binding", &context, &input, &output, exact_out,
                ).unwrap();
                let CandidateCost::Priced(fee) = assessment else { panic!("missing fee") };
                let local = Amount(3u32.into());
                assert_eq!(fee, Amount((if expensive { 9u32 } else { 4 }).into()));
                (
                    SharedObjective::new(input.clone(), output.clone(), &local, exact_out),
                    SharedObjective::new(input, output, &fee, exact_out),
                )
            });
            assert!(scores[0].0.compare(&scores[1].0, exact_out).is_gt());
            assert!(scores[0].1.compare(&scores[1].1, exact_out).is_lt());

            let (context, execution, input, output) = arbitrum_execution(exact_out, false);
            let quote = json!({"kind":if exact_out {"EXACT_OUT"} else {"EXACT_IN"},
                "consumedIn":input, "grossBuyAmount":output,
                "quality":{"costRanking":{"scope":ARBITRUM_RANKING,
                    "costAdjustmentApplied":true,"selectedExecution":execution,
                    "priceBookHash":"prices","publicationRevision":0,
                    "optimizer":{"selected_cost_token_units":"4"}}}});
            recheck_ordered_fee(&quote, &execution, &context).unwrap();
            for field in ["/transaction/data", "/costs/arbitrumFeeEstimate/anchor/block_hash",
                "/costs/estimatedPayerNetNativeDebit", "/costs/l1DataNative",
                "/costs/transactionEconomics/costBasis"] {
                let mut changed = execution.clone();
                *changed.pointer_mut(field).unwrap() = "0x1234".into();
                assert!(recheck_ordered_fee(&quote, &changed, &context).is_err(), "{field}");
            }
            let mut missing = execution;
            missing["costs"]["chainFeeCompleteness"] = "LOCAL_EVM_ONLY".into();
            for key in ["arbitrumFeeEstimate", "estimatedPayerNetNativeDebit", "l1DataNative"] {
                missing["costs"].as_object_mut().unwrap().remove(key);
            }
            assert!(missing_arbitrum_fee(&missing));
            assert!(retryable_worker_absence(ARBITRUM_UNAVAILABLE));
            assert!(matches!(assess_evm_execution(
                &missing, "binding", &context, &input, &output, exact_out,
            ).unwrap(), CandidateCost::Unavailable));
            assert!(recheck_ordered_fee(&quote, &missing, &context).is_err());
        }
    }

    #[test]
    fn arbitrum_selected_execution_publishes_bound_estimates_in_both_directions() {
        use crate::execution_binding::check_arbitrum_estimate;
        for exact_out in [false, true] {
            let (context, mut execution, input, output) = arbitrum_execution(exact_out, false);
            let (_, mut ranking, mut quote) = disclosure_record(exact_out, "4");
            execution["quoteKind"] = quote["kind"].clone();
            execution["costs"]["deductedFromQuoteOutput"] = false.into();
            let economics = &mut execution["costs"]["transactionEconomics"];
            economics["deductedFromQuoteOutput"] = false.into();
            economics["valuationTimestampMs"] = 10_000.into();
            economics["sellPrice"] = json!({"token":context.sell_token});
            economics["buyPrice"] = json!({"token":context.buy_token});
            ranking["scope"] = ARBITRUM_RANKING.into();
            ranking["chainFeeCompleteness"] = arbitrum_completeness(&execution).into();
            ranking["priceBookHash"] = "prices".into();
            ranking["publicationRevision"] = 0.into();
            ranking["selectedExecution"] = execution.clone();
            ranking["candidateExecutions"]["plan"] = execution.clone();
            quote["chainKey"] = context.chain_key.clone().into();
            quote["economicPolicyHash"] = "test-config".into();
            quote["snapshotRef"]["block"] = json!({
                "chain_key":context.chain_key,"number_or_slot":100,"timestamp_ms":10_000,
                "hash":format!("0x{}", "ab".repeat(32)),
                "parent_hash":format!("0x{}", "cd".repeat(32)),
            });
            quote["consumedIn"] = json!(input);
            quote["grossBuyAmount"] = json!(output);
            disclose(&mut quote, &ranking, &context, "plan", &input, &output).unwrap();
            quote["quality"] = json!({"costRanking":ranking});
            crate::cost_fallback::publish_amount(&mut quote, cost_token(&context, exact_out)).unwrap();
            check_arbitrum_estimate(&quote).unwrap();
            recheck_ordered_fee(&quote, &execution, &context).unwrap();
            assert_eq!(quote["feeAdjustedAmount"]["signedAmountAtoms"], if exact_out { "16" } else { "6" });
            assert_eq!(quote["feeAdjustedAmount"]["rankingApplied"], true);
            assert_eq!(quote["costs"]["payerNetNativeDebit"], "3");
            assert_eq!(quote["costs"]["l1DataNative"], "1");
            assert_eq!(quote["costs"]["estimatedPayerNetNativeDebit"], "4");
            for field in [
                "/snapshotRef/block/hash",
                "/economicPolicyHash",
                "/quality/costRanking/selectedExecution/transaction/data",
                "/quality/costRanking/selectedExecution/costs/arbitrumFeeEstimate/estimateHash",
                "/costs/estimatedPayerNetNativeDebit",
            ] {
                let mut changed = quote.clone();
                *changed.pointer_mut(field).unwrap() = "0x1234".into();
                assert!(check_arbitrum_estimate(&changed).is_err(), "{field}");
            }
        }
    }

    #[test]
    fn legacy_economics_require_the_same_book_and_an_explicit_zero_rank_revision() {
        let legacy = json!({"priceBookHash":"prices"});
        let zero = json!({"priceBookHash":"prices","publicationRevision":0});
        assert!(valuation_matches(&zero, &legacy));
        assert!(valuation_matches(&zero, &zero));
        assert!(!valuation_matches(&legacy, &legacy));
        assert!(!valuation_matches(&zero, &json!({"priceBookHash":"other"})));
        for revision in [Value::Null, json!("0"), json!(false), json!(-1), json!(1)] {
            let other = json!({"priceBookHash":"prices","publicationRevision":revision});
            assert!(!valuation_matches(&zero, &other));
            assert!(!valuation_matches(&other, &legacy));
        }
    }

    #[test]
    fn legacy_evm_fees_bind_both_disclosure_and_verified_replay() {
        for exact_out in [false, true] {
            let (context, mut ranking, mut quote) = disclosure_record(exact_out, "4");
            ranking["scope"] = "LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY".into();
            ranking["priceBookHash"] = "prices".into();
            ranking["publicationRevision"] = 0.into();
            ranking["selectedExecution"]["costs"]["transactionEconomics"]["priceBookHash"] = "prices".into();
            ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            let input = "12".parse().unwrap();
            let output = "10".parse().unwrap();
            disclose(&mut quote, &ranking, &context, "plan", &input, &output).unwrap();
            assert_eq!(quote["costs"]["sourceEvidence"]["publicationRevision"], 0);
            quote["consumedIn"] = json!(input);
            quote["grossBuyAmount"] = json!(output);
            quote["quality"] = json!({"costRanking": ranking});
            recheck_ordered_fee(&quote, &ranking["selectedExecution"], &context).unwrap();
        }
    }

    #[test]
    fn verified_ordered_execution_replays_the_fee_and_price_book_for_both_amount_directions() {
        for exact_out in [false, true] {
            let (context, mut ranking, mut quote) = disclosure_record(exact_out, "4");
            let mut replay = ranking["selectedExecution"].clone();
            replay["costs"]["transactionEconomics"]["priceBookHash"] = "prices".into();
            replay["costs"]["transactionEconomics"]["publicationRevision"] = 1.into();
            ranking["scope"] = "LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY".into();
            ranking["priceBookHash"] = "prices".into();
            ranking["publicationRevision"] = 1.into();
            quote["consumedIn"] = "12".into();
            quote["grossBuyAmount"] = "10".into();
            quote["quality"] = json!({"costRanking": ranking});
            recheck_ordered_fee(&quote, &replay, &context).unwrap();

            let mut changed = replay.clone();
            changed["costs"]["gasNative"] = "5".into();
            assert_eq!(recheck_ordered_fee(&quote, &changed, &context).unwrap_err().0, "SIMULATION_FAILED");
            replay["costs"]["transactionEconomics"]["publicationRevision"] = 2.into();
            assert_eq!(recheck_ordered_fee(&quote, &replay, &context).unwrap_err().0, "NATIVE_VALUATION_QUOTE_PRICE_CHANGED");
        }
    }
    #[test]
    fn selected_candidate_cost_disclosure_reuses_audited_fees_without_claiming_complete_net() {
        for exact in [false, true] {
            for fee in [
                "4",
                "20",
                "115792089237316195423570985008687907853269984665640564039457584007913129639935",
            ] {
                let (context, ranking, mut quote) = disclosure_record(exact, fee);
                disclose(
                    &mut quote,
                    &ranking,
                    &context,
                    "plan",
                    &"12".parse().unwrap(),
                    &"10".parse().unwrap(),
                )
                .unwrap();
                let costs = &quote["costs"];
                for field in [
                    "gasUnits",
                    "gasNative",
                    "nativeKnownSubtotal",
                    "payerNetNativeDebit",
                    "transactionEconomics",
                    "feeBreakdown",
                    "bindingHash",
                ] {
                    assert_eq!(
                        costs[field], ranking["selectedExecution"]["costs"][field],
                        "{field}"
                    );
                }
                assert_eq!(costs["scope"], "SELECTED_LOCAL_CANDIDATE_TRANSACTION");
                assert_eq!(costs["sourceEvidence"]["planHash"], "plan");
                assert_eq!(costs["sourceEvidence"]["quoteViewId"], "view");
                assert_eq!(costs["sourceEvidence"]["snapshotRef"], quote["snapshotRef"]);
                assert_eq!(costs["completeQuoteCosts"], false);
                assert_eq!(
                    costs["rankingObjective"]["token"],
                    if exact { "sell" } else { "buy" }
                );
                assert_eq!(costs["rankingObjective"]["feeAtoms"], fee);
                assert_eq!(
                    costs["rankingObjective"]["signedAmountAtoms"],
                    ranking["optimizer"]["signed_objective_token_units"]
                );
                assert_eq!(
                    costs["rankingObjective"]["chainFeeCompleteness"],
                    "LOCAL_EVM_ONLY"
                );
                assert_eq!(costs["sourceEvidence"]["productionVerified"], false);
                assert_eq!(costs["ignoredConfiguredActivationCostBuyToken"], "7");
                assert_eq!(costs["proposalActivationCostBuyToken"], "0");
                assert_eq!(costs["configuredActivationCostApplied"], false);
                assert!(costs["totalNativeEstimate"].is_null());
                assert!(costs["netBuyAmountEstimate"].is_null());
                assert!(costs["netSellAmountEstimate"].is_null());
                assert_eq!(costs["deductedFromQuoteOutput"], false);
            }
        }
    }
    #[test]
    fn selected_candidate_disclosure_does_not_borrow_other_plans_or_price_missing_fees() {
        for exact in [false, true] {
            let (context, mut ranking, mut quote) = disclosure_record(exact, "4");
            let original = quote.clone();
            ranking["candidateExecutions"]["other"] = ranking["selectedExecution"].clone();
            ranking["candidateExecutions"]
                .as_object_mut()
                .unwrap()
                .remove("plan");
            ranking["selectedExecution"] = Value::Null;
            ranking["costAdjustmentApplied"] = false.into();
            disclose(
                &mut quote,
                &ranking,
                &context,
                "plan",
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(quote, original);
            let (context, mut ranking, mut quote) = disclosure_record(exact, "4");
            ranking["costAdjustmentApplied"] = false.into();
            ranking["selectedExecution"]["verification"]["success"] = false.into();
            ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            disclose(
                &mut quote,
                &ranking,
                &context,
                "plan",
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(quote, original);
            let (context, mut ranking, mut quote) = disclosure_record(exact, "4");
            ranking["costAdjustmentApplied"] = false.into();
            let fee_key = if exact { "sellTokenFee" } else { "buyTokenFee" };
            ranking["priceBookHash"] = "prices".into();
            ranking["publicationRevision"] = 1.into();
            let economics = &mut ranking["selectedExecution"]["costs"]["transactionEconomics"];
            economics["priceBookHash"] = "prices".into();
            economics["publicationRevision"] = 1.into();
            economics[fee_key] = Value::Null;
            ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            disclose(
                &mut quote,
                &ranking,
                &context,
                "plan",
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(quote["costs"]["gasNative"], "3");
            assert_eq!(quote["costs"]["tokenValuationStatus"], "UNAVAILABLE");
            assert_eq!(quote["costs"]["quoteRankingApplied"], false);

            ranking["selectedExecution"]["costs"]["transactionEconomics"] = Value::Null;
            ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            disclose(
                &mut quote,
                &ranking,
                &context,
                "plan",
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(quote["costs"]["gasNative"], "3");
            assert_eq!(quote["costs"]["tokenValuationStatus"], "UNAVAILABLE");
            assert!(quote["costs"]["sourceEvidence"]["priceBookHash"].is_null());
        }
    }
    #[test]
    fn selected_candidate_disclosure_rejects_cross_plan_bindings_amounts_and_scores() {
        for mode in [
            "selected-plan",
            "quote-plan",
            "map",
            "binding",
            "caller",
            "recipient",
            "input",
            "output",
            "kind",
            "score",
            "objective",
            "unknown-score",
            "unknown-fee",
            "total",
            "net",
            "deducted",
            "price-book",
            "publication-revision",
        ] {
            let (context, mut ranking, mut quote) = disclosure_record(false, "4");
            match mode {
                "selected-plan" => ranking["selectedPlanHash"] = "other".into(),
                "quote-plan" => quote["planHash"] = "other".into(),
                "map" => ranking["candidateExecutions"]["plan"] = Value::Null,
                "binding" => ranking["selectedExecution"]["costs"]["bindingHash"] = "other".into(),
                "caller" => ranking["selectedExecution"]["transaction"]["from"] = "other".into(),
                "recipient" => {
                    ranking["selectedExecution"]["costs"]["transactionEconomics"]["recipient"] =
                        "other".into()
                }
                "input" => {
                    ranking["selectedExecution"]["outcome"]["actual_input_consumed"] = "13".into()
                }
                "output" => {
                    ranking["selectedExecution"]["outcome"]["actual_buy_amount"] = "11".into()
                }
                "kind" => ranking["selectedExecution"]["quoteKind"] = "EXACT_OUT".into(),
                "score" => ranking["optimizer"]["selected_cost_token_units"] = "5".into(),
                "objective" => ranking["optimizer"]["signed_objective_token_units"] = "7".into(),
                "unknown-score" => ranking["optimizer"]["selected_cost_token_units"] = Value::Null,
                "unknown-fee" => {
                    ranking["selectedExecution"]["costs"]["transactionEconomics"]["buyTokenFee"] =
                        Value::Null
                }
                "total" => {
                    ranking["selectedExecution"]["costs"]["totalNativeEstimate"] = "3".into()
                }
                "net" => ranking["selectedExecution"]["costs"]["netBuyAmountEstimate"] = "6".into(),
                "price-book" => ranking["priceBookHash"] = "other-book".into(),
                "publication-revision" => {
                    ranking["priceBookHash"] = "book".into();
                    ranking["publicationRevision"] = 8.into();
                    let economics =
                        &mut ranking["selectedExecution"]["costs"]["transactionEconomics"];
                    economics["priceBookHash"] = "book".into();
                    economics["publicationRevision"] = 7.into();
                }
                _ => ranking["selectedExecution"]["costs"]["deductedFromQuoteOutput"] = true.into(),
            }
            if mode != "map" {
                ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            }
            assert!(
                disclose(
                    &mut quote,
                    &ranking,
                    &context,
                    "plan",
                    &"12".parse().unwrap(),
                    &"10".parse().unwrap()
                )
                .is_err(),
                "{mode}"
            );
        }
    }
    #[tokio::test]
    async fn candidate_cost_bridge_cancels_owned_execution_and_preserves_errors() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = crate::CancelOnDrop(dropped.clone());
        let execution = async move {
            let _guard = guard;
            std::future::pending::<Result<Value>>().await
        };
        let signal = cancelled.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            signal.store(true, Ordering::Release);
        });
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            await_execution(execution, cancelled),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.0, "CANCELLED");
        assert!(dropped.load(Ordering::Acquire));
        let control = Arc::new(AtomicBool::new(false));
        for code in [
            "SIMULATION_WORKER_PROTOCOL",
            "SIMULATION_BUSY",
            "SIMULATION_TIMEOUT",
        ] {
            let error = await_execution(async { Err(err(code)) }, control.clone())
                .await
                .unwrap_err();
            assert_eq!(error.0, code);
            assert!(!control.load(Ordering::Acquire));
        }
        assert_eq!(
            await_execution(async { Ok(json!(1)) }, control.clone())
                .await
                .unwrap(),
            json!(1)
        );
        assert!(!control.load(Ordering::Acquire));
    }
}
