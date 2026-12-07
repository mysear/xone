//! Whole-allocation costs supplied by the service's execution/cost model.
//! The callback must bind its cost and atomic token unit to this allocation,
//! source and request. This module does not authenticate a price or a bank.
//! Unknown costs disable cost ranking for the eligible set. Execution
//! rejections and interrupted checks are excluded from the raw fallback.
use crate::{exact_out::ExactOutAllocation, Allocation};
use num_bigint::BigInt;
use serde::Serialize;
use std::cmp::Ordering;
use xone_domain::{Amount, Result};

pub(crate) const COST_BUDGET_EXHAUSTED: &str = "CANDIDATE_COST_BUDGET_EXHAUSTED";

#[derive(Clone, Debug, Serialize)]
pub struct CostRanking {
    pub model_version: &'static str,
    pub scope: &'static str,
    pub objective: &'static str,
    pub evaluated_candidates: usize,
    pub priced_candidates: usize,
    pub unavailable_candidates: usize,
    pub execution_rejected_candidates: usize,
    pub interrupted_candidates: usize,
    pub cost_adjustment_applied: bool,
    /// Signed, full-width comparison value; negative output is never clamped.
    pub signed_objective_token_units: Option<String>,
    pub selected_cost_token_units: Option<Amount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub best_single_route: Option<SingleRouteCost>,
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
    ExecutionRejected,
    /// This plan's attempt timed out. Further candidates can still compete.
    Interrupted,
    /// The whole cost evaluation budget is exhausted.
    BudgetExhausted,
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
}

pub(crate) type CostEvaluator<'a, A> = dyn FnMut(&A) -> Result<CandidateCost> + 'a;
pub(crate) struct Scorer<'a, A> {
    evaluator: &'a mut CostEvaluator<'a, A>,
    best_split: Option<(A, BigInt, Amount)>,
    best_single_route: Option<(A, BigInt, Amount)>,
    evaluated: usize,
    unavailable: usize,
    rejected: usize,
    interrupted: usize,
}
impl<'a, A: Candidate> Scorer<'a, A> {
    pub(crate) fn new(evaluator: &'a mut CostEvaluator<'a, A>) -> Self {
        Self {
            evaluator,
            best_split: None,
            best_single_route: None,
            evaluated: 0,
            unavailable: 0,
            rejected: 0,
            interrupted: 0,
        }
    }
    pub(crate) fn execution_rejected(&self) -> bool {
        self.rejected > 0
    }
    pub(crate) fn had_interruption(&self) -> bool {
        self.interrupted > 0
    }
    pub(crate) fn best_priced_split(&self) -> Option<&A> {
        self.best_split
            .as_ref()
            .filter(|_| self.unavailable == 0)
            .map(|(allocation, _, _)| allocation)
    }
    pub(crate) fn consider(&mut self, allocation: &A) -> Result<bool> {
        // Only completed checks belong in the ranking counters. A cutoff
        // during pricing can still return the best completed allocation.
        let result = match (self.evaluator)(allocation) {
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
                return Ok(true);
            }
            CandidateCost::ExecutionRejected => {
                self.evaluated += 1;
                self.rejected += 1;
                return Ok(false);
            }
            CandidateCost::Interrupted => {
                self.interrupted += 1;
                return Ok(false);
            }
            CandidateCost::BudgetExhausted => {
                self.interrupted += 1;
                return Err(xone_domain::err(COST_BUDGET_EXHAUSTED));
            }
        };
        cost.to_be_bytes()?;
        self.evaluated += 1;
        let objective = allocation.objective(&cost);
        let best = if allocation.single_route().is_some() {
            &mut self.best_single_route
        } else {
            &mut self.best_split
        };
        if best.as_ref().is_none_or(|(old, score, _)| {
            A::compare_score(&objective, score)
                .then_with(|| allocation.compare_raw(old))
                .is_gt()
        }) {
            *best = Some((allocation.clone(), objective, cost));
        }
        Ok(true)
    }
    pub(crate) fn finish(mut self, fallback: A, evaluated_off_grid: bool) -> (A, CostRanking) {
        let priced = self.evaluated - self.unavailable - self.rejected;
        let selected = if self.unavailable != 0 {
            None
        } else if self.best_split.as_ref().is_some_and(|(split, split_score, _)| {
            self.best_single_route.as_ref().is_none_or(|(single, single_score, _)| {
                A::compare_score(split_score, single_score)
                    .then_with(|| split.compare_raw(single))
                    .is_gt()
            })
        }) {
            self.best_split.take()
        } else {
            self.best_single_route.clone()
        };
        let applied = selected.is_some();
        let mut ranking = CostRanking {
            model_version: "xone-candidate-cost-ranking/4",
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
            execution_rejected_candidates: self.rejected,
            interrupted_candidates: self.interrupted,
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
