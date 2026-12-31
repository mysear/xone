//! Whole-allocation costs supplied by the service's execution/cost model.
//! The callback must bind its cost and atomic token unit to this allocation,
//! source and request. This module does not authenticate a price or a bank.
//! Unknown costs disable cost ranking for the eligible set. Execution
//! rejections and interrupted checks are excluded from the raw fallback
//! unless the caller requires independent verification before returning it.
use crate::{exact_out::ExactOutAllocation, Allocation};
use num_bigint::BigInt;
use serde::Serialize;
use std::cmp::Ordering;
use xone_domain::{Amount, Result};

pub(crate) const COST_BUDGET_EXHAUSTED: &str = "CANDIDATE_COST_BUDGET_EXHAUSTED";
pub const MAX_SPLIT_REFINEMENT_STARTS: usize = 4;
pub const MAX_FEE_TOPOLOGY_PROBES: usize = 32;
pub const FEE_TOPOLOGY_PROBE_TIME_DIVISOR: u32 = 4;

#[derive(Clone, Debug, Serialize)]
pub struct CostRanking {
    pub model_version: &'static str,
    pub scope: &'static str,
    pub objective: &'static str,
    pub evaluated_candidates: usize,
    pub priced_candidates: usize,
    pub unavailable_candidates: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub unverified_candidates: usize,
    pub execution_rejected_candidates: usize,
    pub interrupted_candidates: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub zero_fee_dominated_candidates: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub fee_topology_probes: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub fee_topology_candidates: usize,
    pub cost_adjustment_applied: bool,
    /// Signed, full-width comparison value; negative output is never clamped.
    pub signed_objective_token_units: Option<String>,
    pub selected_cost_token_units: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_single_route: Option<SingleRouteCost>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

#[derive(Clone, Debug, Serialize)]
pub struct SingleRouteCost {
    pub signed_objective_token_units: String,
    pub cost_token_units: Amount,
    pub pools: Vec<String>,
    /// Improvement of the selected fee-adjusted objective in the same atoms.
    pub selected_improvement_token_units: String,
}

/// Swap amounts retain their ordinary allocation semantics. Only `ranking`
/// describes the economic comparison. No chain/price trust is conferred here.
pub struct CostOptimization<T> {
    pub optimization: T,
    pub ranking: CostRanking,
}

/// Assessment of a complete allocation on the quote's execution scope.
#[derive(Clone)]
pub enum CandidateCost {
    Priced(Amount),
    Unavailable,
    /// An already priced candidate strictly beats this candidate even at zero
    /// fees. Its mathematical replay can still seed refinements or shared
    /// execution without entering the priced set.
    ZeroFeeBoundDominated,
    /// Independent execution evidence is required and was unavailable.
    ExecutionUnverified,
    ExecutionRejected,
    /// The ordered adapter cannot bind this topology. Its mathematical plan
    /// may still seed a separately bound and verified shared execution.
    SharedBasisOnly,
    /// This plan's attempt timed out. Further candidates can still compete.
    Interrupted,
    /// The execution plan is built, but fee evaluation ran out of time or
    /// attempts. The service must independently verify the plan before use.
    PendingIndependentVerification,
    /// The ordinary cost budget is exhausted. An independent shared
    /// execution may still be evaluated using this mathematical basis.
    SharedBasisAfterFeeBudget,
    /// No additional cost evaluation is possible.
    BudgetExhausted,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Admission {
    Ordered,
    SharedBasisOnly,
    Rejected,
}

impl From<Option<Amount>> for CandidateCost {
    fn from(value: Option<Amount>) -> Self {
        value.map_or(Self::Unavailable, Self::Priced)
    }
}

/// Score a settled amount against the fee valued in that same token's atoms.
pub fn fee_adjusted_objective(amount: &Amount, cost: &Amount, exact_out: bool) -> BigInt {
    let amount = BigInt::from(amount.0.clone());
    let cost = BigInt::from(cost.0.clone());
    if exact_out {
        amount + cost
    } else {
        amount - cost
    }
}

pub(crate) trait Candidate: Clone {
    const OBJECTIVE: &'static str;
    const FALLBACK_OBJECTIVE: &'static str;
    fn objective(&self, cost: &Amount) -> BigInt;
    fn compare_score(a: &BigInt, b: &BigInt) -> Ordering;
    fn compare_raw(&self, other: &Self) -> Ordering;
    fn single_route(&self) -> Option<&[xone_routing::Edge]>;
    fn same_split_topology(&self, other: &Self) -> bool;
}
impl Candidate for Allocation {
    const OBJECTIVE: &'static str = "MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST";
    const FALLBACK_OBJECTIVE: &'static str = "MAXIMUM_GROSS_BUY_AMOUNT";
    fn objective(&self, cost: &Amount) -> BigInt {
        fee_adjusted_objective(&self.gross_buy_amount, cost, false)
    }
    fn compare_score(a: &BigInt, b: &BigInt) -> Ordering {
        a.cmp(b)
    }
    fn compare_raw(&self, other: &Self) -> Ordering {
        crate::search::compare_exact_in_gross(self, other)
    }
    fn single_route(&self) -> Option<&[xone_routing::Edge]> {
        match self.routes.as_slice() {
            [route] => Some(&route.path.edges),
            _ => None,
        }
    }
    fn same_split_topology(&self, other: &Self) -> bool {
        self.routes
            .iter()
            .map(|route| &route.path.edges)
            .eq(other.routes.iter().map(|route| &route.path.edges))
    }
}
impl Candidate for ExactOutAllocation {
    const OBJECTIVE: &'static str = "MINIMUM_INPUT_PLUS_CANDIDATE_COST";
    const FALLBACK_OBJECTIVE: &'static str = "MINIMUM_REQUIRED_SELL_AMOUNT";
    fn objective(&self, cost: &Amount) -> BigInt {
        fee_adjusted_objective(&self.required_input, cost, true)
    }
    fn compare_score(a: &BigInt, b: &BigInt) -> Ordering {
        b.cmp(a)
    }
    fn compare_raw(&self, other: &Self) -> Ordering {
        other
            .required_input
            .cmp(&self.required_input)
            .then_with(|| self.gross_output().cmp(other.gross_output()))
            .then_with(|| other.routes.len().cmp(&self.routes.len()))
    }
    fn single_route(&self) -> Option<&[xone_routing::Edge]> {
        match self.routes.as_slice() {
            [route] => Some(&route.edges),
            _ => None,
        }
    }
    fn same_split_topology(&self, other: &Self) -> bool {
        self.routes
            .iter()
            .map(|route| &route.edges)
            .eq(other.routes.iter().map(|route| &route.edges))
    }
}

pub(crate) struct SplitLeaders<A> {
    entries: Vec<A>,
}

impl<A: Clone> SplitLeaders<A> {
    pub(crate) fn new() -> Self {
        Self { entries: Vec::new() }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &A> {
        self.entries.iter()
    }

    pub(crate) fn into_entries(self) -> Vec<A> {
        self.entries
    }

    pub(crate) fn consider(
        &mut self,
        candidate: &A,
        compare: impl Fn(&A, &A) -> Ordering,
        same_topology: impl Fn(&A, &A) -> bool,
    ) {
        if let Some(existing) = self.entries.iter().position(|old| same_topology(candidate, old)) {
            if !compare(candidate, &self.entries[existing]).is_gt() {
                return;
            }
            self.entries.remove(existing);
        }
        let position = self.entries.partition_point(|old| !compare(candidate, old).is_gt());
        if position < MAX_SPLIT_REFINEMENT_STARTS {
            self.entries.insert(position, candidate.clone());
            self.entries.truncate(MAX_SPLIT_REFINEMENT_STARTS);
        }
    }
}

#[test]
fn split_leaders_keep_one_best_allocation_per_topology() {
    let mut leaders = SplitLeaders::new();
    for candidate in [(1, 8), (1, 7), (2, 4), (3, 3), (4, 2), (5, 1), (2, 9)] {
        leaders.consider(
            &candidate,
            |left, right| left.1.cmp(&right.1),
            |left, right| left.0 == right.0,
        );
    }
    assert_eq!(leaders.iter().copied().collect::<Vec<_>>(), [(2, 9), (1, 8), (3, 3), (4, 2)]);
}

#[test]
fn priced_candidates_choose_net_winner_then_unavailable_forces_gross_fallback() {
    trait CaseCandidate {
        fn id(&self) -> u8;
        fn amount(&self) -> &Amount;
    }
    macro_rules! define_candidate {
        ($name:ident, $exact_out:expr) => {
            #[derive(Clone)]
            struct $name {
                amount: Amount,
                id: u8,
            }
            impl CaseCandidate for $name {
                fn id(&self) -> u8 {
                    self.id
                }
                fn amount(&self) -> &Amount {
                    &self.amount
                }
            }
            impl Candidate for $name {
                const OBJECTIVE: &'static str = "NET";
                const FALLBACK_OBJECTIVE: &'static str = "GROSS";
                fn objective(&self, cost: &Amount) -> BigInt {
                    fee_adjusted_objective(&self.amount, cost, $exact_out)
                }
                fn compare_score(a: &BigInt, b: &BigInt) -> Ordering {
                    if $exact_out {
                        b.cmp(a)
                    } else {
                        a.cmp(b)
                    }
                }
                fn compare_raw(&self, other: &Self) -> Ordering {
                    if $exact_out {
                        other.amount.cmp(&self.amount)
                    } else {
                        self.amount.cmp(&other.amount)
                    }
                }
                fn single_route(&self) -> Option<&[xone_routing::Edge]> {
                    None
                }
                fn same_split_topology(&self, _other: &Self) -> bool {
                    false
                }
            }
        };
    }
    define_candidate!(ExactInCandidate, false);
    define_candidate!(ExactOutCandidate, true);

    fn run_case<C: Candidate + CaseCandidate>(
        gross: C,
        net: C,
        unavailable_id: Option<u8>,
        reverse_order: bool,
    ) {
        let mut evaluate = |candidate: &C| {
            if unavailable_id == Some(candidate.id()) {
                Ok(CandidateCost::Unavailable)
            } else {
                Ok(CandidateCost::Priced(if candidate.id() == 1 {
                    Amount::checked(20u64.into()).unwrap()
                } else {
                    Amount::zero()
                }))
            }
        };
        let mut scorer = Scorer::new(CandidateChecks {
            evaluate: &mut evaluate,
            priced_seed: None,
            max_plans: None,
        });
        if reverse_order {
            scorer.consider(&net).unwrap();
            scorer.consider(&gross).unwrap();
        } else {
            scorer.consider(&gross).unwrap();
            scorer.consider(&net).unwrap();
        }
        let (selected, ranking) = scorer.finish(gross.clone(), false);
        if unavailable_id.is_none() {
            assert_eq!(selected.id(), net.id());
            assert_eq!(selected.amount(), net.amount());
            assert!(ranking.cost_adjustment_applied);
            assert_eq!(ranking.objective, "NET");
        } else {
            assert_eq!(selected.id(), gross.id());
            assert_eq!(selected.amount(), gross.amount());
            assert!(!ranking.cost_adjustment_applied);
            assert_eq!(ranking.objective, "GROSS");
        }
    }

    for exact_out in [false, true] {
        for unavailable_id in [None, Some(1), Some(2)] {
            for reverse_order in [false, true] {
                if exact_out {
                    run_case(
                        ExactOutCandidate {
                            amount: Amount::checked(90u64.into()).unwrap(),
                            id: 1,
                        },
                        ExactOutCandidate {
                            amount: Amount::checked(91u64.into()).unwrap(),
                            id: 2,
                        },
                        unavailable_id,
                        reverse_order,
                    );
                } else {
                    run_case(
                        ExactInCandidate {
                            amount: Amount::checked(100u64.into()).unwrap(),
                            id: 1,
                        },
                        ExactInCandidate {
                            amount: Amount::checked(99u64.into()).unwrap(),
                            id: 2,
                        },
                        unavailable_id,
                        reverse_order,
                    );
                }
            }
        }
    }
}

pub(crate) type CostEvaluator<'a, A> = dyn FnMut(&A) -> Result<CandidateCost> + 'a;
pub(crate) type AdmissionEvaluator<'a, A> = dyn FnMut(&A) -> Result<bool> + 'a;

pub struct CandidateChecks<'a, A> {
    pub evaluate: &'a mut CostEvaluator<'a, A>,
    /// Index supplied by the same routing search after a complete fee probe.
    /// This changes replay order only. The plan must still pass evaluation.
    pub priced_seed: Option<usize>,
    /// Worker attempts available to ordinary allocations after any reservation
    /// for other execution templates. The evaluator enforces the actual cap.
    pub max_plans: Option<usize>,
}

enum Evaluation<'a, A> {
    Cost(CandidateChecks<'a, A>),
    Admission(&'a mut AdmissionEvaluator<'a, A>),
}

pub(crate) struct Scorer<'a, A> {
    evaluation: Evaluation<'a, A>,
    best_splits: SplitLeaders<(A, BigInt, Amount)>,
    best_single_route: Option<(A, BigInt, Amount)>,
    evaluated: usize,
    unavailable: usize,
    supplement_unavailable: usize,
    unverified: usize,
    rejected: usize,
    shared_basis_only: usize,
    interrupted: usize,
    zero_fee_dominated: usize,
    pub(crate) fee_topology_probes: usize,
    pub(crate) fee_topology_candidates: usize,
}
impl<'a, A: Candidate> Scorer<'a, A> {
    pub(crate) fn new(checks: CandidateChecks<'a, A>) -> Self {
        Self::with_evaluation(Evaluation::Cost(checks))
    }

    pub(crate) fn admission(evaluator: &'a mut AdmissionEvaluator<'a, A>) -> Self {
        Self::with_evaluation(Evaluation::Admission(evaluator))
    }

    fn with_evaluation(evaluation: Evaluation<'a, A>) -> Self {
        Self {
            evaluation,
            best_splits: SplitLeaders::new(),
            best_single_route: None,
            evaluated: 0,
            unavailable: 0,
            supplement_unavailable: 0,
            unverified: 0,
            rejected: 0,
            shared_basis_only: 0,
            interrupted: 0,
            zero_fee_dominated: 0,
            fee_topology_probes: 0,
            fee_topology_candidates: 0,
        }
    }
    pub(crate) fn execution_rejected(&self) -> bool {
        self.rejected > 0
    }
    pub(crate) fn rejection_count(&self) -> usize {
        self.rejected - self.shared_basis_only
    }
    pub(crate) fn unavailable_count(&self) -> usize { self.unavailable }
    pub(crate) fn mark_supplement_unavailable(&mut self) {
        self.supplement_unavailable += 1;
    }
    pub(crate) fn execution_unverified(&self) -> bool {
        self.unverified > 0
    }
    pub(crate) fn ranks_costs(&self) -> bool {
        matches!(self.evaluation, Evaluation::Cost(_))
    }
    pub(crate) fn max_plans(&self) -> Option<usize> {
        match &self.evaluation {
            Evaluation::Cost(checks) => checks.max_plans,
            Evaluation::Admission(_) => None,
        }
    }
    pub(crate) fn single_route_seed_limit(&self, initial_limit: usize, splits: usize) -> usize {
        match self.max_plans() {
            Some(max_plans) if splits > 1 => {
                // Leave worker attempts for executable split proposals. Keep
                // one single-route attempt even when the limit is one plan.
                initial_limit.min(max_plans.div_ceil(2).max(1))
            }
            _ => initial_limit,
        }
    }
    /// Reserve the direct fallback in gross order, then let a known fee
    /// winner take the first replay even if only one evaluation remains.
    pub(crate) fn prioritize_full_seeds<T>(
        &self,
        full_probes: &mut [T],
        seed_limit: usize,
        is_direct: impl Fn(&T) -> bool,
        is_seed: impl Fn(&T, usize) -> bool,
    ) {
        let Evaluation::Cost(checks) = &self.evaluation else {
            return;
        };
        if let Some(max_plans) = checks.max_plans {
            let slots = seed_limit.min(max_plans);
            if slots >= 2 && slots < full_probes.len() {
                if let Some(index) = full_probes.iter().position(is_direct).filter(|&i| i >= slots) {
                    full_probes[1..=index].rotate_right(1);
                }
            }
        }
        if let Some(seed) = checks.priced_seed {
            if let Some(index) = full_probes.iter().position(|path| is_seed(path, seed)) {
                full_probes[..=index].rotate_right(1);
            }
        }
    }
    pub(crate) fn fee_topology_limits(
        &self,
        count: usize,
        evaluated: usize,
        limit: usize,
    ) -> Option<(usize, usize)> {
        let Evaluation::Cost(CandidateChecks {
            max_plans: Some(max_plans),
            ..
        }) = &self.evaluation
        else {
            return None;
        };
        // Both the ordered-adapter gate and the zero-fee bound run before
        // dispatch. Their mathematical replays still count against the grid.
        let attempts =
            self.evaluated - self.zero_fee_dominated - self.shared_basis_only + self.interrupted;
        let remaining = max_plans.saturating_sub(attempts);
        if *max_plans >= count || remaining < 2 {
            return None;
        }
        let math_room = if count <= limit {
            (limit - count).min(limit - evaluated)
        } else {
            (limit - evaluated) / 4
        };
        let probes = math_room
            .min(remaining.saturating_mul(4))
            .min(MAX_FEE_TOPOLOGY_PROBES);
        (probes >= 2).then_some((probes, remaining.div_ceil(2)))
    }
    pub(crate) fn had_interruption(&self) -> bool {
        self.interrupted > 0
    }
    pub(crate) fn priced_splits(&self) -> impl Iterator<Item = &A> {
        let available = self.unavailable <= self.supplement_unavailable;
        self.best_splits
            .iter()
            .filter(move |_| available)
            .map(|(allocation, _, _)| allocation)
    }
    pub(crate) fn consider(&mut self, allocation: &A) -> Result<Admission> {
        // Only completed checks belong in the ranking counters. A cutoff
        // during pricing can still return the best completed allocation.
        let assessment = match &mut self.evaluation {
            Evaluation::Cost(checks) => (checks.evaluate)(allocation),
            Evaluation::Admission(evaluate) => {
                let admitted = evaluate(allocation)?;
                self.evaluated += 1;
                self.rejected += usize::from(!admitted);
                return Ok(if admitted { Admission::Ordered } else { Admission::Rejected });
            }
        };
        let result = match assessment {
            Ok(result) => result,
            Err(error) => {
                self.interrupted += 1;
                return Err(error);
            }
        };
        let cost = match result {
            CandidateCost::Priced(cost) => cost,
            CandidateCost::Unavailable => {
                self.evaluated += 1;
                self.unavailable += 1;
                return Ok(Admission::Ordered);
            }
            CandidateCost::ZeroFeeBoundDominated => {
                self.evaluated += 1;
                self.zero_fee_dominated += 1;
                return Ok(Admission::Ordered);
            }
            CandidateCost::ExecutionRejected => {
                self.evaluated += 1;
                self.rejected += 1;
                return Ok(Admission::Rejected);
            }
            CandidateCost::ExecutionUnverified => {
                self.evaluated += 1;
                self.unverified += 1;
                return Ok(Admission::Rejected);
            }
            CandidateCost::SharedBasisOnly => {
                self.evaluated += 1;
                self.rejected += 1;
                self.shared_basis_only += 1;
                return Ok(Admission::SharedBasisOnly);
            }
            CandidateCost::Interrupted => {
                self.interrupted += 1;
                return Ok(Admission::Rejected);
            }
            CandidateCost::PendingIndependentVerification => {
                self.interrupted += 1;
                return Ok(Admission::Ordered);
            }
            CandidateCost::SharedBasisAfterFeeBudget => {
                self.interrupted += 1;
                return Ok(Admission::SharedBasisOnly);
            }
            CandidateCost::BudgetExhausted => {
                self.interrupted += 1;
                return Err(xone_domain::err(COST_BUDGET_EXHAUSTED));
            }
        };
        cost.to_be_bytes()?;
        self.evaluated += 1;
        let objective = allocation.objective(&cost);
        if allocation.single_route().is_some() {
            if self.best_single_route.as_ref().is_none_or(|(old, score, _)| {
                A::compare_score(&objective, score)
                    .then_with(|| allocation.compare_raw(old))
                    .is_gt()
            }) {
                self.best_single_route = Some((allocation.clone(), objective, cost));
            }
        } else {
            self.best_splits.consider(
                &(allocation.clone(), objective, cost),
                |(new, score, _), (old, previous, _)| {
                    A::compare_score(score, previous).then_with(|| new.compare_raw(old))
                },
                |(new, _, _), (old, _, _)| new.same_split_topology(old),
            );
        }
        Ok(Admission::Ordered)
    }
    pub(crate) fn finish(self, fallback: A, evaluated_off_grid: bool) -> (A, CostRanking) {
        let priced = self.evaluated
            - self.unavailable
            - self.unverified
            - self.rejected
            - self.zero_fee_dominated;
        let best_split = self.best_splits.entries.into_iter().next();
        let selected = if self.unavailable > self.supplement_unavailable {
            None
        } else if best_split.as_ref().is_some_and(|(split, split_score, _)| {
            self.best_single_route.as_ref().is_none_or(|(single, single_score, _)| {
                A::compare_score(split_score, single_score)
                    .then_with(|| split.compare_raw(single))
                    .is_gt()
            })
        }) {
            best_split
        } else {
            self.best_single_route.clone()
        };
        let applied = selected.is_some();
        let mut ranking = CostRanking {
            model_version: "xone-candidate-cost-ranking/5",
            scope: if evaluated_off_grid {
                "EVALUATED_COMPLETE_ALLOCATIONS_ON_AND_OFF_ORDERED_GRID"
            } else {
                "EVALUATED_COMPLETE_ALLOCATIONS_WITHIN_ORDERED_GRID"
            },
            objective: if applied {
                A::OBJECTIVE
            } else {
                A::FALLBACK_OBJECTIVE
            },
            evaluated_candidates: self.evaluated,
            priced_candidates: priced,
            unavailable_candidates: self.unavailable,
            unverified_candidates: self.unverified,
            execution_rejected_candidates: self.rejected,
            interrupted_candidates: self.interrupted,
            zero_fee_dominated_candidates: self.zero_fee_dominated,
            fee_topology_probes: self.fee_topology_probes,
            fee_topology_candidates: self.fee_topology_candidates,
            cost_adjustment_applied: applied,
            signed_objective_token_units: None,
            selected_cost_token_units: None,
            best_single_route: None,
        };
        if let Some((allocation, objective, cost)) = selected {
            ranking.best_single_route =
                self.best_single_route
                    .and_then(|(single, baseline, single_cost)| {
                        let edges = single.single_route()?;
                        Some(SingleRouteCost {
                            signed_objective_token_units: baseline.to_string(),
                            cost_token_units: single_cost,
                            pools: edges.iter().map(|edge| edge.pool_id.clone()).collect(),
                            selected_improvement_token_units: (&objective - &baseline)
                                .magnitude()
                                .to_string(),
                        })
                    });
            ranking.signed_objective_token_units = Some(objective.to_string());
            ranking.selected_cost_token_units = Some(cost);
            return (allocation, ranking);
        }
        (fallback, ranking)
    }
}
