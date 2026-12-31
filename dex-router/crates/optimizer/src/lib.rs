use num_bigint::{BigInt, BigUint};
use num_traits::Zero;
pub mod constant_product_bound;
pub mod cost_scoring;
pub mod exact_out;
mod reserve_curve_bound;
mod search;
pub mod shared_v2;
pub use cost_scoring::MAX_SPLIT_REFINEMENT_STARTS;
pub const MAX_CURVES: usize = reserve_curve_bound::MAX_CURVES;
pub use search::{
    optimize_with_admission, optimize_with_budgeted_candidate_checks, optimize_with_candidate_checks,
    optimize_with_costs, optimize_with_costs_and_refinement,
    optimize_with_limits, optimize_with_refinement_cutoff, OptimizationLimits, OptimizationResult,
    EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR, EXACT_IN_GRID_PREFIXES_PER_CELL,
    GRID_ADMISSION_EVALUATION_DIVISOR, INDEPENDENT_GRID_REPLAY_POLICY, MAX_INDEPENDENT_GRID_REPLAYS,
    MAX_INDEPENDENT_GRID_PARTS, MIN_INDEPENDENT_GRID_EVALUATIONS,
    MAX_LOCAL_SPLIT_EXPANSIONS, MAX_LOCAL_SPLIT_MERGES,
    MAX_LOCAL_SPLIT_ORDER_SWAPS,
    MAX_LOCAL_SPLIT_ROUTE_REPLACEMENTS, MAX_OFF_GRID_CONFLICT_RETRIES, MAX_SHARED_CAPACITY_ORDERS,
    MAX_SHARED_CURVE_PAIRS, MAX_SHARED_INTEGER_PLANS, MAX_SHARED_PAIR_ATOMS, MAX_SHARED_TRIPLE_PROPOSALS, MAX_SPLITS,
    MAX_SHARED_TRIPLE_NEIGHBORS, SHARED_TRIPLE_RADIUS,
    MAX_SHARED_V2_PAIR_ESTIMATES, MAX_SHARED_V2_PAIR_PROPOSALS,
    MAX_SHARED_V2_TRIPLE_ESTIMATES, MAX_SHARED_V2_TRIPLE_HOPS, MAX_SHARED_V2_TRIPLE_PROPOSALS,
    MAX_BASE_MIXED_V3_PROPOSALS, MAX_V3_ACTIVE_ROUTE_PROPOSALS, MAX_V3_ACTIVE_SHARED_PROPOSALS,
    MAX_V3_ROUNDING_BOUNDARIES, MAX_V3_ROUNDING_PROPOSALS,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
use xone_domain::{err, Amount, Pool, Result};
use xone_routing::{
    exact_in_amount_trace, evaluate_path_owned, evaluate_path_owned_with_trace, CandidatePaths, Edge,
    ExactInAmountTrace, Funds, PathQuote,
    PreparedExactInSnapshot,
};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocatedRoute {
    pub path: PathQuote,
    pub amount_in: Amount,
    pub amount_out: Amount,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allocation {
    pub sell_amount: Amount,
    pub gross_buy_amount: Amount,
    pub net_buy_amount: Amount,
    pub refund: Amount,
    pub routes: Vec<AllocatedRoute>,
    // Evidence comes from the same ordered replay as the allocation. The
    // execution-plan wire format and commitment keep their existing fields.
    #[serde(skip)]
    pub route_amounts: Vec<ExactInAmountTrace>,
}

impl Allocation {
    /// Signed exact-in objective used while comparing candidates. The public
    /// `net_buy_amount` remains clamped at zero for compatibility with the
    /// wire format.
    pub(crate) fn signed_net_buy_amount(&self, activation_cost: &Amount) -> BigInt {
        BigInt::from(self.gross_buy_amount.0.clone())
            - BigInt::from(activation_cost.0.clone()) * BigInt::from(self.routes.len())
    }
}
/// Check a replacement ordered allocation against the same cumulative-floor
/// boundaries used when searching. ExactOut uses targets, not surplus delivery.
pub fn allocation_on_grid<'a>(
    total: &Amount,
    parts: usize,
    amounts: impl IntoIterator<Item = &'a Amount>,
) -> bool {
    !total.0.is_zero()
        && parts > 0
        && search::on_grid(total, parts, amounts.into_iter().map(|q| &q.0))
}

#[test]
fn replacement_grid_uses_cumulative_integer_boundaries() {
    let total = Amount(11u32.into());
    let small = Amount(3u32.into());
    let large = Amount(8u32.into());
    assert!(allocation_on_grid(&total, 3, [&small, &large]));
    assert!(!allocation_on_grid(&total, 3, [&large, &small]));
    assert!(!allocation_on_grid(&total, 0, [&total]));
    assert!(!allocation_on_grid(&Amount::zero(), 3, [&small]));
}

pub fn evaluate_allocation(
    pools: &[Pool],
    routes: &[AllocatedRoute],
    activation_cost: &Amount,
) -> Result<Allocation> {
    evaluate_allocation_context(pools, routes.iter().map(input_leg), activation_cost, None, true)
}
pub fn evaluate_allocation_with_funds(
    pools: &[Pool],
    routes: &[AllocatedRoute],
    activation_cost: &Amount,
    funds: Funds<'_>,
) -> Result<Allocation> {
    evaluate_allocation_context(pools, routes.iter().map(input_leg), activation_cost, Some(funds), true)
}

type InputLeg<'a> = (&'a [Edge], &'a [String], &'a Amount);
fn input_leg(route: &AllocatedRoute) -> InputLeg<'_> {
    (&route.path.edges, &route.path.tokens, &route.amount_in)
}

fn validate_token_binding<'a>(
    edges: &[xone_routing::Edge],
    tokens: &[String],
    pool_for: impl Fn(&str) -> Option<&'a Pool>,
) -> Result<()> {
    if edges.is_empty() || tokens.len() != edges.len() + 1 {
        return Err(err("INVALID_ALLOCATION_PATH"));
    }
    for (i, edge) in edges.iter().enumerate() {
        let pool = pool_for(&edge.pool_id).ok_or_else(|| err("MISSING_POOL"))?;
        let from = edge.from_token.as_deref().unwrap_or(if edge.zero_for_one {
            &pool.token0
        } else {
            &pool.token1
        });
        if tokens[i] != from || tokens[i + 1] != edge.to {
            return Err(err("ALLOCATION_PATH_TOKEN_MISMATCH"));
        }
    }
    Ok(())
}

fn validate_candidate_pair<'a>(
    pools: &[Pool],
    paths: impl IntoIterator<Item = (&'a [xone_routing::Edge], &'a [String])>,
) -> Result<()> {
    let mut by_id = BTreeMap::new();
    let chain = pools.first().map(|pool| pool.chain_key.as_str());
    for pool in pools {
        if Some(pool.chain_key.as_str()) != chain {
            return Err(err("CROSS_CHAIN_ROUTE"));
        }
        if by_id.insert(pool.pool_id.as_str(), pool).is_some() {
            return Err(err("DUPLICATE_PHYSICAL_POOL"));
        }
    }
    let mut pair = None;
    for (edges, tokens) in paths {
        validate_token_binding(edges, tokens, |id| by_id.get(id).copied())?;
        let endpoints = (&tokens[0], &tokens[edges.len()]);
        if pair.is_some_and(|previous| previous != endpoints) {
            return Err(err("ALLOCATION_TOKEN_MISMATCH"));
        }
        pair = Some(endpoints);
    }
    Ok(())
}
fn evaluate_allocation_context<'a>(
    pools: &[Pool],
    routes: impl ExactSizeIterator<Item = InputLeg<'a>> + Clone,
    activation_cost: &Amount,
    funds: Option<Funds<'_>>,
    complete: bool,
) -> Result<Allocation> {
    evaluate_allocation_context_prepared(pools, routes, activation_cost, funds, complete, None)
}

pub(crate) fn evaluate_allocation_context_prepared<'a>(
    pools: &[Pool],
    routes: impl ExactSizeIterator<Item = InputLeg<'a>> + Clone,
    activation_cost: &Amount,
    funds: Option<Funds<'_>>,
    complete: bool,
    prepared: Option<&PreparedExactInSnapshot>,
) -> Result<Allocation> {
    if prepared.is_none() {
        xone_domain::validate_pool_dependencies(pools.iter())?;
    }
    let route_rows = routes.clone().collect::<Vec<_>>();
    let (_, endpoints, _) = route_rows.first().copied().ok_or_else(|| err("NO_ROUTE"))?;
    if funds.is_some()
        && route_rows.len() > 1
        && route_rows.iter().any(|(edges, ..)| {
            edges.iter().any(|edge| edge.protocol == xone_domain::trident::PROFILE)
        })
    {
        return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
    }
    let mut state = prepared.map_or_else(
        || {
            pools
                .iter()
                .map(|pool| (pool.pool_id.clone(), pool.clone()))
                .collect()
        },
        |prepared| prepared.scope_for_paths(route_rows.iter().map(|(edges, ..)| *edges)),
    );
    let mut out = BigUint::zero();
    let mut total = BigUint::zero();
    let mut recomputed = Vec::new();
    let record_amounts = complete
        && (route_rows.len() > 1
            || route_rows.iter().any(|(edges, ..)| {
                edges.len() > 1 || edges.iter().any(|edge| edge.protocol == xone_domain::trident::PROFILE)
            }));
    let mut route_amounts = Vec::with_capacity(if record_amounts {
        route_rows.len()
    } else {
        0
    });
    if prepared.is_none() && state.len() != pools.len() {
        return Err(err("DUPLICATE_PHYSICAL_POOL"));
    }
    let solana = pools
        .first()
        .is_some_and(|pool| pool.chain_key.starts_with("solana:"));
    let sell = endpoints.first().ok_or_else(|| err("INVALID_PATH"))?;
    let buy = endpoints.last().ok_or_else(|| err("INVALID_PATH"))?;
    for (edges, tokens, amount_in) in route_rows {
        if amount_in.0.is_zero() {
            return Err(err("INVALID_ALLOCATION_PATH"));
        }
        validate_token_binding(edges, tokens, |id| state.get(id))?;
        if tokens.first() != Some(sell) || tokens.last() != Some(buy) {
            return Err(err("ALLOCATION_TOKEN_MISMATCH"));
        }
        let (result, next_state) = if let Some(prepared) = prepared {
            if record_amounts {
                let mut trace = exact_in_amount_trace(&state, edges, amount_in);
                let (result, next_state) = prepared.replay_owned(
                    state,
                    edges,
                    amount_in,
                    funds,
                    Some(&mut trace),
                )?;
                if trace.amounts.len() != trace.amount_units.len()
                    || trace.amounts.last() != Some(&result)
                {
                    return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
                }
                route_amounts.push(trace);
                (result, next_state)
            } else {
                let (result, next_state) =
                    prepared.replay_owned(state, edges, amount_in, funds, None)?;
                (result, next_state)
            }
        } else if record_amounts {
            let (trace, next_state) = evaluate_path_owned_with_trace(state, edges, amount_in, funds)?;
            let result = trace
                .amounts
                .last()
                .cloned()
                .ok_or_else(|| err("EXECUTION_ALLOCATION_MISMATCH"))?;
            route_amounts.push(trace);
            (result, next_state)
        } else {
            evaluate_path_owned(state, edges, amount_in, funds)?
        };
        state = next_state;
        out += &result.0;
        total += &amount_in.0;
        if solana && (out.bits() > 64 || total.bits() > 64) {
            return Err(err("EXACT_IN_SOLANA_AMOUNT_WIDTH"));
        }
        let path = PathQuote {
            edges: edges.to_vec(), tokens: tokens.to_vec(), amount_out: result.clone(), amount_in: amount_in.clone(),
        };
        recomputed.push(AllocatedRoute {
            path,
            amount_in: amount_in.clone(),
            amount_out: result,
        });
    }
    let cost = &activation_cost.0 * BigUint::from(recomputed.len());
    let net = if out > cost {
        &out - cost
    } else {
        BigUint::zero()
    };
    Ok(Allocation {
        sell_amount: Amount::checked(total)?,
        gross_buy_amount: Amount::checked(out)?,
        net_buy_amount: Amount::checked(net)?,
        refund: Amount::zero(),
        routes: recomputed,
        route_amounts,
    })
}
/// Replays each proposal against shared physical state in execution order.
/// Exact grid enumeration is used when it fits the work budget; larger scopes
/// retain a bounded indicative result and expose exhaustion through the report.
pub fn optimize(
    pools: &[Pool],
    paths: &(impl CandidatePaths<PathQuote> + ?Sized),
    input: &Amount,
    parts: usize,
    max_splits: usize,
    cost: &Amount,
) -> Result<Allocation> {
    optimize_bounded(pools, paths, input, parts, max_splits, cost, None)
}
#[derive(Clone, Copy)]
pub struct OptimizationExecution<'a> {
    pub budget: Option<(&'a AtomicBool, Instant)>,
    pub funds: Option<Funds<'a>>,
}

pub struct RefinementExecution<'a> {
    pub execution: OptimizationExecution<'a>,
    pub refine_until: Instant,
}

pub struct ExactInCandidates<'a> {
    paths: &'a [PathQuote],
    primary_count: usize,
    deferred: &'a [(usize, Vec<Edge>)],
    split_seed: &'a [(usize, Amount)],
}

/// Supplement-only rescues have no incumbent and get the ordinary allocation
/// budget. Otherwise keep both allocation and fee reservations on the prefix.
pub fn primary_path_count<Q>(paths: &(impl CandidatePaths<Q> + ?Sized)) -> usize {
    let total = paths.priced().len();
    let primary = total - paths.supplement_count();
    if primary == 0 { total } else { primary }
}

impl<'a> ExactInCandidates<'a> {
    pub fn from_search(result: &'a xone_routing::SearchResult) -> Self {
        Self { split_seed: &result.split_seed, ..(&result.candidates).into() }
    }
}

impl<'a, T: CandidatePaths<PathQuote> + ?Sized> From<&'a T> for ExactInCandidates<'a> {
    fn from(paths: &'a T) -> Self {
        Self {
            paths: paths.priced(),
            primary_count: primary_path_count(paths),
            split_seed: &[],
            deferred: paths.deferred(),
        }
    }
}

const REFINEMENT_CUTOFF: &str = "OPTIMIZER_REFINEMENT_CUTOFF";

#[derive(Clone, Copy)]
struct AllocationExecution<'a> {
    runtime: OptimizationExecution<'a>,
    refinement_until: Option<Instant>,
}

impl AllocationExecution<'_> {
    fn attained_bound<'p>(
        &self,
        pools: &[Pool],
        paths: impl IntoIterator<Item = &'p [xone_routing::Edge]>,
        objective: constant_product_bound::Objective<'_>,
    ) -> Result<Option<constant_product_bound::Bound>> {
        self.check(true)?;
        let Some(index) = constant_product_bound::PoolIndex::new(pools) else {
            return Ok(None);
        };
        let bound = index.evaluate_while(paths, objective, || self.check(true).is_ok());
        self.check(true)?;
        let bound = match bound {
            Err(error) if error.0 == constant_product_bound::BOUND_MISMATCH => None,
            result => result?,
        };
        Ok(bound.filter(constant_product_bound::Bound::is_tight))
    }

    fn check_deadline(&self) -> Result<()> {
        if self.runtime.budget.is_some_and(|(cancel, deadline)| {
            cancel.load(Ordering::Relaxed) || Instant::now() >= deadline
        }) {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        Ok(())
    }

    fn check(&self, has_complete_allocation: bool) -> Result<()> {
        self.check_deadline()?;
        if has_complete_allocation
            && self
                .refinement_until
                .is_some_and(|cutoff| Instant::now() >= cutoff)
        {
            return Err(err(REFINEMENT_CUTOFF));
        }
        Ok(())
    }

    fn finish(&self, refinement: Result<()>) -> Result<bool> {
        match refinement {
            Ok(()) => self.check_deadline().map(|()| false),
            Err(error) if self.refinement_until.is_some() && error.0 == REFINEMENT_CUTOFF => {
                self.check_deadline().map(|()| true)
            }
            Err(error) => Err(error),
        }
    }

    fn finish_allocation(&self, refinement: Result<()>, has_best: bool) -> Result<(bool, bool)> {
        match self.finish(refinement) {
            Err(error) if error.0 == cost_scoring::COST_BUDGET_EXHAUSTED => {
                self.check_deadline()?;
                if has_best {
                    Ok((false, true))
                } else {
                    Err(err("BUDGET_EXHAUSTED"))
                }
            }
            Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" && has_best => {
                self.check_deadline()?;
                Ok((false, true))
            }
            Ok(deadline_hit) => {
                let exhausted = xone_protocol_math::work_budget::traversal_usage()
                    .is_some_and(|usage| usage.exhausted);
                if exhausted && !has_best {
                    return Err(err("TRAVERSAL_BUDGET_EXHAUSTED"));
                }
                Ok((deadline_hit, exhausted))
            }
            Err(error) => Err(error),
        }
    }
}

pub const GRID_TRAVERSAL_POLICY: &str = "HALF_REMAINING_STEPS_FOR_GRID_PROBES_V1";
pub const SPLIT_EVALUATION_POLICY: &str = "RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39";
pub const SPLIT_REFINEMENT_START_POLICY: &str = "RESERVE_HALF_REMAINING_EVALUATIONS_FOR_OTHER_STARTS_V1";
pub const SPLIT_SEED_TRAVERSAL_POLICY: &str = "HALF_REMAINING_STEPS_FOR_ORDERED_SPLIT_SEEDS_V1";
pub const EARLY_SPLIT_REFINEMENT_TRAVERSAL_POLICY: &str = "QUARTER_REMAINING_STEPS_FOR_EARLY_SPLIT_REFINEMENT_V1";

/// Number of ordered grid plans, capped at one above the evaluation budget.
/// The returned count excludes partial probes and off-grid refinements.
pub fn ordered_grid_plan_count(
    paths: usize,
    amount: &Amount,
    limits: OptimizationLimits,
) -> (usize, bool) {
    let count = search::proposal_count(
        paths,
        0,
        limits.distinct_parts(amount),
        limits.max_splits,
        limits.max_evaluations,
    );
    (count, count <= limits.max_evaluations)
}

// Leave traversal work for replaying the grid winner against the full
// snapshot. The phase charges failed probes but restores the request ceiling.
fn with_grid_traversal_budget<T>(calculate: impl FnOnce() -> T) -> (T, bool) {
    use xone_protocol_math::work_budget::{traversal_usage, with_traversal_phase};

    let Some(usage) = traversal_usage() else {
        return (calculate(), false);
    };
    let remaining = usage.limit.saturating_sub(usage.consumed);
    let (result, phase) = with_traversal_phase(remaining / 2, calculate);
    (result, phase.is_some_and(|usage| usage.exhausted))
}

// Optional pre-grid passes leave traversal work for ordered allocation,
// including retries of plans interrupted by the smaller phase ceiling.
fn with_split_traversal_budget(divisor: u64, calculate: impl FnOnce() -> Result<()>) -> Result<()> {
    use xone_protocol_math::work_budget::{traversal_usage, with_traversal_phase};

    let Some(outer) = traversal_usage() else {
        return calculate();
    };
    let remaining = outer.limit.saturating_sub(outer.consumed);
    let (result, phase) = with_traversal_phase(remaining / divisor, calculate);
    match result {
        Err(error)
            if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED"
                && phase.is_some_and(|usage| usage.exhausted && usage.limit < outer.limit) =>
        {
            Ok(())
        }
        result => result,
    }
}

#[test]
fn ordered_split_seed_leaves_traversal_work_for_the_grid() {
    use xone_protocol_math::{v3::quote_exact_in, work_budget::with_traversal_budget};

    let pool: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    let amount: Amount = "1000".parse().unwrap();
    let seed = || quote_exact_in(&pool, &amount, false).map(|_| ());
    let (grid, usage) = with_traversal_budget(1, || {
        with_split_traversal_budget(2, seed)?;
        seed()
    })
    .unwrap();
    grid.unwrap();
    assert_eq!(usage.consumed, 1);
    assert!(!usage.exhausted);

    let (grid, usage) = with_traversal_budget(0, || with_split_traversal_budget(2, seed)).unwrap();
    assert_eq!(grid.unwrap_err().0, "TRAVERSAL_BUDGET_EXHAUSTED");
    assert!(usage.exhausted);
}

pub fn optimize_bounded(
    pools: &[Pool],
    paths: &(impl CandidatePaths<PathQuote> + ?Sized),
    input: &Amount,
    parts: usize,
    max_splits: usize,
    cost: &Amount,
    budget: Option<(&AtomicBool, Instant)>,
) -> Result<Allocation> {
    optimize_bounded_with_funds(
        pools,
        paths,
        input,
        parts,
        max_splits,
        cost,
        OptimizationExecution {
            budget,
            funds: None,
        },
    )
}
pub fn optimize_bounded_with_funds(
    pools: &[Pool],
    paths: &(impl CandidatePaths<PathQuote> + ?Sized),
    input: &Amount,
    parts: usize,
    max_splits: usize,
    cost: &Amount,
    execution: OptimizationExecution<'_>,
) -> Result<Allocation> {
    Ok(optimize_with_limits(
        pools,
        paths,
        input,
        cost,
        OptimizationLimits {
            parts,
            max_splits,
            max_evaluations: 100_000,
        },
        execution,
    )?
    .allocation)
}

#[cfg(test)]
mod prepared_allocation_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn fixture() -> Vec<Pool> {
        let snapshot: xone_domain::Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/evm/baseline.json"
        ))
        .unwrap();
        snapshot.pools
    }

    fn route(pool: &Pool, from: &str, to: &str, amount: &Amount) -> AllocatedRoute {
        AllocatedRoute {
            path: PathQuote {
                amount_in: amount.clone(),
                edges: vec![Edge {
                    orca_two_hop: false,
                    pool_id: pool.pool_id.clone(),
                    protocol: pool.protocol.clone(),
                    zero_for_one: pool.token0 == from,
                    to: to.to_owned(),
                    from_token: None,
                }],
                tokens: vec![from.to_owned(), to.to_owned()],
                amount_out: Amount::zero(),
            },
            amount_in: amount.clone(),
            amount_out: Amount::zero(),
        }
    }

    #[test]
    fn prepared_exact_in_allocation_matches_public_full_allocation() {
        let pools = fixture();
        let amount: Amount = "100".parse().unwrap();
        let routes = vec![
            route(&pools[2], "A", "C", &amount),
            route(&pools[3], "A", "C", &amount),
        ];
        let public = evaluate_allocation(&pools, &routes, &Amount::zero()).unwrap();
        let bank = pools.iter().map(|pool| (pool.pool_id.clone(), pool.clone())).collect::<BTreeMap<_, _>>();
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let prepared_allocation = evaluate_allocation_context_prepared(
            &pools,
            routes.iter().map(input_leg),
            &Amount::zero(),
            None,
            true,
            Some(&prepared),
        )
        .unwrap();
        assert_eq!(prepared_allocation, public);
        assert_eq!(prepared_allocation.route_amounts, public.route_amounts);
    }

    #[test]
    fn prepared_exact_in_allocation_with_funds_matches_public_full_allocation() {
        let pools = fixture();
        let amount: Amount = "100".parse().unwrap();
        let routes = vec![
            route(&pools[3], "A", "C", &amount),
            route(&pools[2], "A", "C", &amount),
        ];
        let funds = Funds {
            sender: "0x1111111111111111111111111111111111111111",
            recipient: "0x2222222222222222222222222222222222222222",
        };
        let public = evaluate_allocation_with_funds(&pools, &routes, &Amount::zero(), funds)
            .unwrap();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let prepared = PreparedExactInSnapshot::new(&bank, Some(funds)).unwrap();
        let prepared_allocation = evaluate_allocation_context_prepared(
            &pools,
            routes.iter().map(input_leg),
            &Amount::zero(),
            Some(funds),
            true,
            Some(&prepared),
        )
        .unwrap();
        assert_eq!(prepared_allocation, public);
        assert_eq!(prepared_allocation.route_amounts, public.route_amounts);
    }

    #[test]
    fn prepared_exact_in_allocation_failure_matches_public_error() {
        let pools = fixture();
        let amount = Amount::zero();
        let routes = vec![route(&pools[2], "A", "C", &amount)];
        let public_error = evaluate_allocation(&pools, &routes, &Amount::zero()).unwrap_err();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let prepared_error = evaluate_allocation_context_prepared(
            &pools,
            routes.iter().map(input_leg),
            &Amount::zero(),
            None,
            true,
            Some(&prepared),
        )
        .unwrap_err();
        assert_eq!(prepared_error, public_error);
    }
}
