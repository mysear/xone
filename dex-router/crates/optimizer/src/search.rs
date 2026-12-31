use super::{
    evaluate_allocation_context_prepared, AllocatedRoute, Allocation, AllocationExecution,
    ExactInCandidates, OptimizationExecution, RefinementExecution, REFINEMENT_CUTOFF,
};
use crate::constant_product_bound::{self, Bound, Objective};
use crate::cost_scoring::{
    Admission, AdmissionEvaluator, Candidate, CandidateChecks, CandidateCost, CostEvaluator, CostOptimization,
    Scorer, SplitLeaders, MAX_SPLIT_REFINEMENT_STARTS,
};
use crate::reserve_curve_bound::{Quantity, MAX_CURVES};
use num_bigint::{BigInt, BigUint};
use num_traits::{One, ToPrimitive, Zero};
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet, HashSet},
    time::Instant,
};
use xone_domain::{err, Amount, Pool, Result};
use xone_routing::{Edge, PathQuote};

mod shared_v2_triples;
mod v3_rounding;
pub(crate) use shared_v2_triples::independent_v2_prices;
pub use shared_v2_triples::{
    MAX_SHARED_V2_PAIR_ESTIMATES, MAX_SHARED_V2_PAIR_PROPOSALS,
    MAX_SHARED_V2_TRIPLE_ESTIMATES, MAX_SHARED_V2_TRIPLE_HOPS, MAX_SHARED_V2_TRIPLE_PROPOSALS,
};

pub const MAX_BASE_MIXED_V3_PROPOSALS: usize = 2;
pub const MAX_V3_ACTIVE_ROUTE_PROPOSALS: usize = 2;
pub const MAX_V3_ACTIVE_SHARED_PROPOSALS: usize = 4;
pub const MAX_V3_ROUNDING_BOUNDARIES: usize = 4;
pub const MAX_V3_ROUNDING_PROPOSALS: usize = 2;
pub const MAX_SPLITS: usize = xone_routing::MAX_SPLIT_PATHS;
pub const MAX_INDEPENDENT_GRID_PARTS: usize = 32;
pub const EXACT_IN_GRID_PREFIXES_PER_CELL: usize = 4;
pub const MAX_LOCAL_SPLIT_ROUTE_REPLACEMENTS: usize = 32;
pub const MAX_LOCAL_SPLIT_ORDER_SWAPS: usize = MAX_SPLITS * (MAX_SPLITS - 1) / 2;
pub const MAX_LOCAL_SPLIT_MERGES: usize = MAX_SPLITS * (MAX_SPLITS - 1);
pub const MAX_LOCAL_SPLIT_EXPANSIONS: usize = 32;
pub const MAX_OFF_GRID_CONFLICT_RETRIES: usize = 4;
pub const MAX_SHARED_CAPACITY_ORDERS: usize = 8;
pub const MAX_SHARED_PAIR_ATOMS: usize = 128;
pub const MAX_SHARED_CURVE_PAIRS: usize = 4;
/// Maximum number of ordered integer allocations in a small shared graph,
/// including whole orders on split-eligible paths.
pub const MAX_SHARED_INTEGER_PLANS: usize = 4096;
/// Two allocations, three positions for the remainder and six physical orders.
pub const MAX_SHARED_TRIPLE_PROPOSALS: usize = 2 * 3 * 6;
pub const SHARED_TRIPLE_RADIUS: usize = 3;
pub const MAX_SHARED_TRIPLE_NEIGHBORS: usize = (2 * SHARED_TRIPLE_RADIUS + 1).pow(2) * 6;
pub const EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR: usize = 4;
// A grid split needs at least two shard probes and one complete replay.
pub const MIN_INDEPENDENT_GRID_EVALUATIONS: usize = 3;
pub const GRID_ADMISSION_EVALUATION_DIVISOR: usize = 2;
pub const MAX_INDEPENDENT_GRID_REPLAYS: usize = 4;
pub const INDEPENDENT_GRID_REPLAY_POLICY: &str = "UNTRIED_ORDERED_PLANS_WITH_ADMISSION_ALTERNATIVES";

pub(super) fn independent_grid_replay_limit(remaining: usize, admission: bool) -> usize {
    // Most of the phase remains available for new shard prices.
    if admission {
        (remaining / 4).clamp(1, MAX_INDEPENDENT_GRID_REPLAYS)
    } else {
        1
    }
}

pub(super) fn retain_grid_completion<T>(
    completions: &mut Vec<T>,
    completion: T,
    limit: usize,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
) {
    let position = completions.partition_point(|old| !compare(&completion, old).is_lt());
    if position < limit {
        completions.insert(position, completion);
        if completions.len() > limit {
            completions.pop();
        }
    }
}

pub(super) fn independent_grid_evaluation_end(
    evaluated: usize,
    remaining: usize,
    complete: bool,
    admission: bool,
) -> usize {
    if !complete {
        evaluated + remaining / 3
    } else if admission {
        // A rejected grid winner must leave room for ordered alternatives.
        evaluated + remaining / GRID_ADMISSION_EVALUATION_DIVISOR
    } else {
        evaluated + remaining
    }
}

pub(super) fn compare_exact_in_gross(left: &Allocation, right: &Allocation) -> std::cmp::Ordering {
    left.gross_buy_amount
        .cmp(&right.gross_buy_amount)
        .then_with(|| right.routes.len().cmp(&left.routes.len()))
}

pub(super) fn shared_pool_pairs<'a>(
    pools: &'a [Pool],
    paths: impl Iterator<Item = &'a [Edge]>,
    max_pairs: usize,
    can_pair: impl Fn(usize, usize) -> bool,
    check: impl Fn() -> Result<()>,
) -> Result<Vec<(usize, usize)>> {
    if max_pairs == 0 {
        return Ok(Vec::new());
    }
    let by_id = pools
        .iter()
        .map(|pool| (pool.pool_id.as_str(), pool))
        .collect::<BTreeMap<_, _>>();
    let mut access = Vec::new();
    let mut pairs = Vec::new();
    for (right, edges) in paths.enumerate() {
        check()?;
        let resources = xone_routing::route_state_access(edges, |id| by_id.get(id).copied());
        for (left, other) in access.iter().enumerate() {
            if can_pair(left, right) && xone_routing::route_state_conflicts(other, &resources) {
                pairs.push((left, right));
                if pairs.len() == max_pairs {
                    return Ok(pairs);
                }
            }
        }
        access.push(resources);
    }
    Ok(pairs)
}

/// Visit each positive composition in every admissible physical execution
/// order. One route may be restricted to the first fill. Returning false from
/// the visitor stops generation as soon as the queue has enough work.
fn visit_integer_splits(
    first: &[usize],
    following: &[usize],
    remaining: usize,
    depth: usize,
    plan: &mut Vec<(usize, BigUint)>,
    visit: &mut impl FnMut(&[(usize, BigUint)]) -> Result<bool>,
) -> Result<bool> {
    let widths = if depth == 1 { remaining..=remaining } else { 1..=remaining - depth + 1 };
    for width in widths {
        for &index in if plan.is_empty() { first } else { following } {
            if plan.iter().any(|&(path, _)| path == index) {
                continue;
            }
            plan.push((index, BigUint::from(width)));
            let more = if depth == 1 {
                visit(plan)?
            } else {
                visit_integer_splits(first, following, remaining - width, depth - 1, plan, visit)?
            };
            plan.pop();
            if !more {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Integer rounding can make a three-way split profitable even when every
/// two-way starting point resists local improvement. Vary the order
/// independently of the amounts because earlier fills change the shared pool.
fn visit_shared_triples(
    paths: [usize; 3],
    total: usize,
    quantity: Quantity,
    mut visit: impl FnMut(&[(usize, BigUint)]) -> Result<bool>,
) -> Result<()> {
    let [a, b, c] = paths;
    let orders = [[a, b, c], [a, c, b], [b, a, c], [b, c, a], [c, a, b], [c, b, a]];
    let center = (total + 1) / 3;
    let mut tried = BTreeSet::new();
    let mut all_orders = |amounts: [usize; 3]| -> Result<bool> {
        if amounts.contains(&0) || !tried.insert(amounts) {
            return Ok(true);
        }
        for order in orders {
            let plan = std::array::from_fn::<_, 3, _>(|i| (order[i], BigUint::from(amounts[i])));
            if !visit(&plan)? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    // Preserve the ExactIn proposal prefix for requests with little budget.
    if matches!(quantity, Quantity::Input) {
        for share in [center, total / 4 + 1] {
            for position in 0..3 {
                let mut amounts = [share; 3];
                amounts[position] = total - 2 * share;
                if !all_orders(amounts)? {
                    return Ok(());
                }
            }
        }
    }
    // Walk concentric squares so smaller corrections run first. The third
    // fill receives the exact remainder, never a rounded approximation.
    for radius in 0..=SHARED_TRIPLE_RADIUS {
        let range = center.saturating_sub(radius)..=center + radius;
        for first in range.clone() {
            for second in range.clone() {
                if first.abs_diff(center).max(second.abs_diff(center)) != radius {
                    continue;
                }
                if first + second < total && !all_orders([first, second, total - first - second])? {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

/// Keep only path references until the cheaper integer plans have actually
/// been scored. A soft deadline in the reserve scan must preserve their best.
pub(super) struct DeferredTriple<'a> {
    pools: &'a [Pool],
    paths: [&'a [Edge]; 3],
    eligible: [usize; 3],
    atoms: usize,
    parts: usize,
    quantity: Quantity,
}

impl DeferredTriple<'_> {
    pub(super) fn queue(
        self,
        pending: &mut std::vec::IntoIter<Vec<(usize, BigUint)>>,
        remaining: usize,
        seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
        check: impl Fn() -> Result<()>,
    ) -> Result<()> {
        // Never replace the pending candidate that witnesses an allocation limit.
        if pending.len() != 0 || remaining < MAX_SHARED_V2_TRIPLE_PROPOSALS {
            return Ok(());
        }
        check()?;
        // Keep all existing triple slots ahead of any extra two-route seeds.
        let pairs = remaining >= MAX_SHARED_V2_TRIPLE_PROPOSALS + MAX_SHARED_V2_PAIR_PROPOSALS;
        let estimates = shared_v2_triples::propose(self.pools, self.paths, self.atoms, self.quantity, pairs, check)?;
        let total = Amount(BigUint::from(self.atoms));
        let mut plans = Vec::new();
        for estimate in estimates {
            let candidate: Vec<_> = estimate.into_iter()
                .map(|(i, amount)| (self.eligible[i], BigUint::from(amount))).collect();
            if !on_grid(&total, self.parts, candidate.iter().map(|(_, amount)| amount))
                && seen.insert(candidate.clone())
            {
                plans.push(candidate);
            }
        }
        *pending = plans.into_iter();
        Ok(())
    }
}

/// Shared fills depend on the rounded state left by earlier legs. After
/// ordinary refinement and grid replay, cover the remaining integer plans
/// even when no grid split beat a whole order. The search space is bounded
/// before enumeration, independently of the request's remaining work.
pub(super) fn remaining_shared_splits<'a>(
    pools: &'a [Pool],
    paths: impl Iterator<Item = (usize, &'a [Edge])>,
    total: &Amount,
    remaining: OptimizationLimits,
    quantity: Quantity,
    first_only: &[bool],
    seen: &BTreeSet<Vec<(usize, BigUint)>>,
    check: impl Fn() -> Result<()>,
) -> Result<(Vec<Vec<(usize, BigUint)>>, Option<DeferredTriple<'a>>)> {
    let Some(n) = total.0.to_usize() else {
        return Ok((Vec::new(), None));
    };
    if n <= remaining.parts || n > MAX_SHARED_INTEGER_PLANS || remaining.max_splits < 2 {
        return Ok((Vec::new(), None));
    }
    let (eligible, edges): (Vec<_>, Vec<_>) = paths.unzip();
    let restricted = |index: usize| first_only.get(index) == Some(&true);
    let following: Vec<_> = eligible.iter().copied().filter(|&i| !restricted(i)).collect();
    let count = eligible.len();
    let depth = remaining.off_grid_split_limit(total, count).min(following.len() + 1);
    if depth < 2 || (count == 2 && n > MAX_SHARED_PAIR_ATOMS) {
        return Ok((Vec::new(), None));
    }
    let oversized = proposal_count(count, count - following.len(), n, depth, MAX_SHARED_INTEGER_PLANS)
        > MAX_SHARED_INTEGER_PLANS;
    if oversized && !(count == 3 && depth == 3
        && following.len() == 3 && n <= MAX_SHARED_PAIR_ATOMS) {
        return Ok((Vec::new(), None));
    }
    let can_pair = |a: usize, b: usize| !restricted(eligible[a]) || !restricted(eligible[b]);
    if shared_pool_pairs(pools, edges.iter().copied(), 1, can_pair, &check)?.is_empty() {
        return Ok((Vec::new(), None));
    }

    // The caller drained previous queues. Keep one extra proposal so a
    // depleted evaluation budget is visible as pending work and truncation.
    let mut plans = Vec::new();
    let mut enqueue = |candidate: &[(usize, BigUint)]| {
        check()?;
        if !seen.contains(candidate)
            && !on_grid(total, remaining.parts, candidate.iter().map(|(_, amount)| amount))
        {
            plans.push(candidate.to_vec());
        }
        Ok(plans.len() <= remaining.max_evaluations)
    };
    if oversized {
        let eligible = [eligible[0], eligible[1], eligible[2]];
        visit_shared_triples(eligible, n, quantity, enqueue)?;
        debug_assert!(plans.len() <= MAX_SHARED_TRIPLE_PROPOSALS + MAX_SHARED_TRIPLE_NEIGHBORS);
        return Ok((plans, Some(DeferredTriple {
            pools, paths: [edges[0], edges[1], edges[2]], eligible, atoms: n, parts: remaining.parts, quantity,
        })));
    }
    let mut plan = Vec::with_capacity(depth);
    for size in 2..=depth {
        let complete = visit_integer_splits(&eligible, &following, n, size, &mut plan, &mut enqueue)?;
        if !complete {
            break;
        }
    }
    Ok((plans, None))
}

#[cfg(test)]
fn shared_integer_path() -> [Edge; 1] {
    [Edge {
        pool_id: "shared".into(),
        protocol: "uniswap-v2".into(),
        zero_for_one: true,
        to: "B".into(),
        from_token: None,
        orca_two_hop: false,
    }]
}

#[test]
fn oversized_shared_triples_preserve_seeds_and_refine_both_quantities() {
    let shared = shared_integer_path();
    let generate = |atoms: usize, parts, quantity, budget, seen: &BTreeSet<_>| {
        remaining_shared_splits(
            &[],
            [0, 2, 3].into_iter().map(|i| (i, shared.as_slice())),
            &Amount(BigUint::from(atoms)),
            OptimizationLimits { parts, max_splits: 3, max_evaluations: budget },
            quantity, &[], seen, || Ok(()),
        ).unwrap().0
    };
    let mut seen = BTreeSet::new();
    let plans = generate(53, 4, Quantity::Input, 500, &seen);
    let output = generate(53, 4, Quantity::Output, 500, &seen);
    // The equal-third seeds overlap the square; the 1:1:2 seeds do not.
    assert_eq!(plans.len(), MAX_SHARED_TRIPLE_NEIGHBORS + 18);
    assert_eq!(plans.iter().collect::<BTreeSet<_>>().len(), plans.len());
    for plan in &plans[..MAX_SHARED_TRIPLE_PROPOSALS] {
        assert_eq!(plan.iter().map(|p| p.0).collect::<BTreeSet<_>>(), BTreeSet::from([0, 2, 3]));
        let mut amounts = plan.iter().map(|p| p.1.to_usize().unwrap()).collect::<Vec<_>>();
        amounts.sort_unstable();
        assert!(amounts == [17, 18, 18] || amounts == [14, 14, 25]);
    }
    assert_eq!(output.len(), 294);
    assert_eq!(output.iter().collect::<BTreeSet<_>>().len(), output.len());
    let mut previous_radius = 0;
    for plan in &output {
        assert!(plans.contains(plan));
        let amounts: Vec<_> = plan.iter().map(|p| p.1.to_usize().unwrap()).collect();
        let radius = amounts[0].abs_diff(18).max(amounts[1].abs_diff(18));
        assert!((previous_radius..=3).contains(&radius));
        previous_radius = radius;
        assert_eq!(amounts.iter().sum::<usize>(), 53);
        assert!(amounts.iter().all(|&amount| amount > 0));
        assert_eq!(plan.iter().map(|p| p.0).collect::<BTreeSet<_>>(), BTreeSet::from([0, 2, 3]));
    }
    assert!(generate(MAX_SHARED_PAIR_ATOMS + 1, 4, Quantity::Input, 100, &seen).is_empty());
    assert!(generate(MAX_SHARED_PAIR_ATOMS + 1, 4, Quantity::Output, 100, &seen).is_empty());
    // Exact thirds already appeared in the grid in all six orders.
    assert_eq!(generate(54, 3, Quantity::Output, 500, &seen).len(), 288);
    assert_eq!(generate(54, 3, Quantity::Input, 500, &seen).len(), 306);
    seen.insert(plans[0].clone());
    // Keep one pending candidate beyond the remaining evaluation budget.
    assert_eq!(generate(53, 4, Quantity::Input, 2, &seen), plans[1..4]);
    seen.insert(output[0].clone());
    assert_eq!(generate(53, 4, Quantity::Output, 2, &seen), output[1..4]);
}

#[test]
fn reserve_scan_respects_queued_neighbors_and_propagates_deadlines() {
    use std::sync::atomic::AtomicBool;

    let shared = shared_integer_path();
    for quantity in [Quantity::Input, Quantity::Output] {
        let mut seen = BTreeSet::new();
        let batch = || remaining_shared_splits(
            &[],
            [0, 2, 3].into_iter().map(|i| (i, shared.as_slice())),
            &Amount(BigUint::from(53usize)),
            OptimizationLimits { parts: 4, max_splits: 3, max_evaluations: 500 },
            quantity, &[], &BTreeSet::new(), || Ok(()),
        ).unwrap();
        let (plans, deferred) = batch();
        let mut pending = plans.into_iter();
        let count = pending.len();
        assert!(count >= MAX_SHARED_TRIPLE_NEIGHBORS);
        deferred.unwrap().queue(&mut pending, 500, &mut seen, || panic!("early scan")).unwrap();
        assert_eq!(pending.len(), count);
        seen.extend(pending.by_ref());
        assert_eq!(seen.len(), count);
        batch().1.unwrap().queue(&mut pending, 5, &mut seen, || panic!("insufficient budget")).unwrap();

        let cancelled = AtomicBool::new(false);
        let execution = AllocationExecution {
            runtime: OptimizationExecution {
                budget: Some((&cancelled, Instant::now() + std::time::Duration::from_secs(60))),
                funds: None,
            },
            refinement_until: Some(Instant::now()),
        };
        let mut refine = || batch().1.unwrap().queue(&mut pending, 6, &mut seen, || execution.check(true));
        // A soft cutoff preserves the scored incumbent and reports the deadline.
        assert_eq!(execution.finish_allocation(refine(), true).unwrap(), (true, false));
        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(execution.finish_allocation(refine(), true).unwrap_err().0, "BUDGET_EXHAUSTED");
        assert_eq!(seen.len(), count);
    }
}

#[test]
fn shared_integer_completion_bounds_work_and_preserves_route_restrictions() {
    let shared = shared_integer_path();
    // Index 1 is a single-route-only path omitted by the caller.
    let generate = |atoms: usize, first_only: &[bool], budget: usize, seen: &BTreeSet<_>| {
        remaining_shared_splits(
            &[],
            [0, 2, 3, 4].into_iter().map(|i| (i, shared.as_slice())),
            &Amount(BigUint::from(atoms)),
            OptimizationLimits { parts: 3, max_splits: 4, max_evaluations: budget },
            Quantity::Input, first_only,
            seen,
            || Ok(()),
        ).unwrap().0
    };
    let mut seen = BTreeSet::new();
    // At eleven atoms, 4,084 ordered plans include 52 grid points. The
    // twelfth atom pushes the space past the independent work ceiling.
    assert_eq!(generate(11, &[], 0, &seen).len(), 1);
    assert_eq!(generate(11, &[], 4, &seen).len(), 5);
    let plans = generate(11, &[], 4096, &seen);
    assert_eq!(plans.len(), 4084 - 52);
    assert!(plans.iter().any(|plan| plan.len() == 4));
    assert_eq!(plans.iter().collect::<BTreeSet<_>>().len(), plans.len());
    assert!(generate(12, &[], 4096, &seen).is_empty());
    assert!(generate(usize::MAX, &[], 4096, &seen).is_empty());

    let first_only = [true, false, true, false, false];
    seen.insert(vec![(2, BigUint::one()), (3, BigUint::from(10u8))]);
    let plans = generate(11, &first_only, 4096, &seen);
    // Six valid ordered pairs and four valid triples, minus grid and seen.
    assert_eq!(plans.len(), 6 * (10 - 2) + 4 * (45 - 1) - 1);
    for plan in plans {
        assert!(!seen.contains(&plan));
        assert!(plan.iter().all(|&(i, _)| i != 1));
        assert!(plan[1..].iter().all(|&(i, _)| !first_only[i]));
        assert_eq!(plan.iter().map(|(_, x)| x).sum::<BigUint>(), BigUint::from(11u8));
    }
}

pub(super) fn balanced_shared_pair_plans<'a>(
    pairs: &'a [(usize, usize)],
    total: &'a Amount,
    parts: usize,
    refine: bool,
) -> impl Iterator<Item = Vec<(usize, BigUint)>> + 'a {
    let low = parts / 2;
    let high = parts - low;
    // Give every pair its original allocation before swapping the uneven
    // grid widths assigned to the two routes.
    [(low, high), (high, low)]
        .into_iter()
        .enumerate()
        .filter(move |(pass, _)| *pass == 0 || low != high)
        .flat_map(move |(_, (a, b))| {
            pairs.iter().flat_map(move |&(left, right)| {
                [[(left, a), (right, b)], [(right, b), (left, a)]]
            })
        })
        .flat_map(move |[(first, width), (second, _)]| {
            let left = &total.0 * width / parts;
            let right = &total.0 - &left;
            // Reversing grid widths moves a remainder atom to a different
            // route. Also replay the same quantities in reverse execution
            // order before a truncated search moves on to another split.
            let reverse = (refine && right != &total.0 * (parts - width) / parts)
                .then(|| vec![(second, right.clone()), (first, left.clone())]);
            std::iter::once(vec![(first, left), (second, right)]).chain(reverse)
        })
}

#[test]
fn reversed_balanced_amounts_can_land_on_a_different_grid_boundary() {
    let total = Amount(5u8.into());
    let plans = balanced_shared_pair_plans(&[(0, 1)], &total, 4, true).collect::<Vec<_>>();
    assert_eq!(plans[0], vec![(0, 2u8.into()), (1, 3u8.into())]);
    assert_eq!(plans[1], vec![(1, 3u8.into()), (0, 2u8.into())]);
    let mut replay = capacity_grid_plan(&total, 4, &plans[1]).unwrap();
    assert_eq!(replay, [(1, 3), (0, 4)]);
    grid_widths(&mut replay);
    assert_eq!(replay, [(1, 3), (0, 1)]);
    assert_eq!(balanced_shared_pair_plans(&[(0, 1)], &total, 4, false).count(), 2);
    let even = Amount(100u8.into());
    assert_eq!(balanced_shared_pair_plans(&[(0, 1)], &even, 4, true).count(), 2);
}

fn isolated_pool_accounting(pool: &Pool) -> bool {
    let family = xone_domain::protocols::protocol(&pool.protocol).map(|profile| profile.family);
    match family {
        Some("v2" | "v3" | "aero") => pool.multi_asset.is_none(),
        // LFJ v2.1 changes only the pair's bins, parameters and oracle.
        Some("lfj") => pool.lfj.is_some() && pool.adapter_version == xone_domain::lfj::ADAPTER,
        Some("raydium") => pool.raydium_cpmm.is_some(),
        Some("rayclmm") => {
            pool.raydium_clmm.is_some()
                && xone_domain::raydium_clmm::supports_classic_profile(&pool.protocol)
        }
        Some("orca") => {
            pool.orca_whirlpool
                .as_ref()
                .is_some_and(|state| state.token_2022.is_none())
                && xone_domain::orca::supports_classic_profile(&pool.protocol)
        }
        _ => false,
    }
}

fn transfers_managed_bpt(pool: &Pool, by_id: &BTreeMap<&str, &Pool>) -> bool {
    [&pool.token0, &pool.token1].into_iter().any(|token| {
        by_id
            .get(token.as_str())
            .and_then(|issuer| issuer.multi_asset.as_ref())
            .is_some_and(|state| state.managed_v2.is_some())
    })
}

/// Keep a bounded set whose pool identities and accounting are independent.
/// The caller still needs ordered replay when the set excludes any split route.
pub(super) fn independent_grid_scope<'a>(
    pools: &[Pool],
    paths: impl Iterator<Item = (usize, &'a [Edge])>,
    allow_partial: bool,
    check: impl Fn() -> Result<()>,
) -> Result<Option<(Vec<usize>, bool)>> {
    let by_id: BTreeMap<_, _> = pools
        .iter()
        .map(|pool| (pool.pool_id.as_str(), pool))
        .collect();
    if by_id.len() != pools.len() {
        return Ok(None);
    }
    let mut selected = Vec::new();
    let mut complete = true;
    for (index, edges) in paths {
        check()?;
        if selected.len() == MAX_SPLITS {
            complete = false;
            break;
        }
        if independent_paths_indexed(
            &by_id,
            selected.iter().map(|&(_, path)| path).chain(std::iter::once(edges)),
        ) {
            selected.push((index, edges));
        } else if allow_partial {
            complete = false;
        } else {
            return Ok(None);
        }
    }
    if selected.len() < 2 || (!complete && !allow_partial) {
        return Ok(None);
    }
    Ok(Some((selected.into_iter().map(|(index, _)| index).collect(), complete)))
}

fn independent_paths_indexed<'a>(
    by_id: &BTreeMap<&str, &Pool>,
    paths: impl IntoIterator<Item = &'a [Edge]>,
) -> bool {
    let mut physical = BTreeSet::new();
    let mut endpoints = None;
    for path in paths {
        let Some(first) = path.first() else {
            return false;
        };
        let Some(pool) = by_id.get(first.pool_id.as_str()) else {
            return false;
        };
        let start = if first.zero_for_one {
            &pool.token0
        } else {
            &pool.token1
        };
        let end = &path[path.len() - 1].to;
        if endpoints.is_some_and(|pair| pair != (start, end)) {
            return false;
        }
        endpoints = Some((start, end));
        for edge in path {
            let Some(pool) = by_id.get(edge.pool_id.as_str()) else {
                return false;
            };
            // Vault wallets, base-pool dependencies and manager accounting
            // have cross-pool effects and require an ordered replay.
            if !isolated_pool_accounting(pool) || !physical.insert(edge.pool_id.as_str()) {
                return false;
            }
            // A transfer through an ordinary pair can also update the BPT
            // issuer's tracked wallets, even when no path swaps at the issuer.
            if transfers_managed_bpt(pool, by_id) {
                return false;
            }
        }
    }
    true
}

#[derive(Clone, Copy, Debug)]
pub struct OptimizationLimits {
    pub parts: usize,
    pub max_splits: usize,
    /// Includes unsuccessful proposals and partial seed evaluations.
    pub max_evaluations: usize,
}

impl OptimizationLimits {
    /// When parts exceed the amount, cumulative floor visits every integer
    /// atom and repeats some boundaries. One part per atom represents the
    /// same grid without those zero-width intervals.
    pub fn distinct_parts(self, amount: &Amount) -> usize {
        self.parts.min(amount.0.to_usize().unwrap_or(usize::MAX))
    }

    pub fn off_grid_split_limit(self, amount: &Amount, path_count: usize) -> usize {
        self.max_splits
            .min(path_count)
            .min(amount.0.to_usize().unwrap_or(usize::MAX))
    }

    pub(super) fn single_route_seed_limit(
        self,
        path_count: usize,
        splits: usize,
        full_probes: usize,
    ) -> usize {
        if splits > 1 && path_count > 1
            && (full_probes < path_count || self.max_evaluations <= path_count)
        {
            // Whole-order replays of partial routes can crowd out the splits
            // they were discovered for. Even full routes should leave room
            // for splits when replaying every single route would use the budget.
            let budget = (self.max_evaluations / 2).max(usize::from(full_probes > 0));
            if full_probes > 0 {
                full_probes.min(budget)
            } else {
                path_count.min(budget)
            }
        } else {
            path_count
        }
    }
}

#[test]
fn mixed_full_and_partial_candidates_leave_split_budget() {
    let limits = OptimizationLimits {
        parts: 4,
        max_splits: 2,
        max_evaluations: 5,
    };
    assert_eq!(limits.single_route_seed_limit(5, 2, 1), 1);
    assert_eq!(limits.single_route_seed_limit(5, 2, 5), 2);
    assert_eq!(limits.single_route_seed_limit(4, 2, 4), 4);

    let one = OptimizationLimits {
        max_evaluations: 1,
        ..limits
    };
    assert_eq!(one.single_route_seed_limit(5, 2, 1), 1);
    assert_eq!(one.single_route_seed_limit(5, 2, 0), 0);
}

// A filter can reject one execution order even for disjoint pools. Give
// the first rejected equal pair one retry before replacing its participants.
// A failed swap or an input-cap miss is not an execution-filter rejection.
#[derive(Default)]
pub(super) struct CapacityReplays {
    retried: bool,
}

impl CapacityReplays {
    pub(super) fn try_seed(
        &mut self,
        seed: Vec<(usize, BigUint)>,
        seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
        first_only: &[bool],
        grid_only: Option<(&Amount, usize)>,
        mut replay: impl FnMut(Vec<(usize, BigUint)>) -> Result<bool>,
    ) -> Result<()> {
        // Reversing equal quantities cannot change grid membership.
        if grid_only.is_some_and(|(total, parts)| {
            !on_grid(total, parts, seed.iter().map(|(_, amount)| amount))
        }) || !seen.insert(seed.clone()) {
            return Ok(());
        }
        let reverse = match seed.as_slice() {
            [a, b] if !self.retried && a.1 == b.1 && first_only.get(a.0) != Some(&true) => {
                Some(vec![b.clone(), a.clone()])
            }
            _ => None,
        };
        if replay(seed)? {
            if let Some(reverse) = reverse.filter(|plan| seen.insert(plan.clone())) {
                self.retried = true;
                replay(reverse)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn capacity_seeds<'a>(
    by_id: &'a BTreeMap<&'a str, &'a Pool>,
    target: &'a Amount,
    max_splits: usize,
    input_limit: Option<&'a Amount>,
    allow_shrunk_final: bool,
    first_only: &'a [bool],
    probes: impl Iterator<Item = (usize, &'a Amount, &'a Amount, &'a [Edge])> + Clone + 'a,
    can_continue: impl Fn() -> bool + Clone + 'a,
) -> impl Iterator<Item = Vec<(usize, BigUint)>> + 'a {
    let check = move || {
        if can_continue() {
            Ok(())
        } else {
            Err(err(REFINEMENT_CUTOFF))
        }
    };
    capacity_seed_results(
        by_id,
        target,
        max_splits,
        input_limit,
        allow_shrunk_final,
        first_only,
        probes,
        check,
    )
    .filter_map(|result| match result.expect("capacity seed search interrupted") {
        CapacitySeed::Plan(plan) => Some(plan),
        CapacitySeed::Truncated => None,
    })
}

#[derive(Debug)]
pub(super) enum CapacitySeed {
    Plan(Vec<(usize, BigUint)>),
    Truncated,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn capacity_seed_results<'a>(
    by_id: &'a BTreeMap<&'a str, &'a Pool>,
    target: &'a Amount,
    max_splits: usize,
    input_limit: Option<&'a Amount>,
    allow_shrunk_final: bool,
    first_only: &'a [bool],
    probes: impl Iterator<Item = (usize, &'a Amount, &'a Amount, &'a [Edge])> + Clone + 'a,
    check: impl Fn() -> Result<()> + Clone + 'a,
) -> impl Iterator<Item = Result<CapacitySeed>> + 'a {
    std::iter::once_with(move || -> Box<dyn Iterator<Item = Result<CapacitySeed>> + 'a> {
        if let Err(error) = check() {
            return Box::new(std::iter::once(Err(error)));
        }
        let (complete, first) = greedy_capacity_seed(
            by_id, target, max_splits, input_limit, allow_shrunk_final, false, first_only, probes.clone(),
        );
        if let Err(error) = check() {
            return Box::new(std::iter::once(Err(error)));
        }
        // Shared probes are useful starting quantities, but their independent
        // capacities cannot prove a fill. The caller replays each order in full.
        let (shared_complete, shared) = greedy_capacity_seed(
            by_id, target, max_splits, input_limit, allow_shrunk_final, true, first_only, probes.clone(),
        );
        if let Err(error) = check() {
            return Box::new(std::iter::once(Err(error)));
        }
        // Spend alternate attempts on routes that actually consumed capacity
        // or occupied pools in the first attempt.
        let skipped = first
            .iter()
            .take(4)
            .map(|(index, _)| *index)
            .collect::<Vec<_>>();
        let shared_skipped = shared.iter().take(4).map(|(index, _)| *index)
            .collect::<Vec<_>>();
        let shared_probes = probes.clone();
        let bounded_probes = probes.clone();
        let bounded = std::iter::once_with(move || {
            if let Err(error) = check() {
                return Some(Err(error));
            }
            if complete {
                return None;
            }
            let bounded_check = check.clone();
            match xone_routing::bounded_split_capacity(
                bounded_probes.map(|(path, amount, input, edges)| xone_routing::SplitCapacityProbe {
                    path,
                    amount,
                    input,
                    edges,
                    first_only: first_only.get(path).copied().unwrap_or(false),
                }),
                target,
                input_limit,
                max_splits,
                |id| by_id.get(id).copied(),
                bounded_check,
                |_, _, _| Ok(allow_shrunk_final),
            ) {
                Ok(result) => match result.cover {
                    Some(cover) => Some(Ok(CapacitySeed::Plan(cover))),
                    None => match result.termination {
                        xone_routing::SplitCapacityTermination::Complete => None,
                        xone_routing::SplitCapacityTermination::RouteLimit
                        | xone_routing::SplitCapacityTermination::CheckLimit => {
                            Some(Ok(CapacitySeed::Truncated))
                        }
                    },
                },
                Err(error) => Some(Err(error)),
            }
        })
        .flatten();
        // A shared seed that fails replay can be blocked by the first route's
        // state changes. Try replacing leading participants as well as reordering.
        let replacement = move |skip, allow_shared| {
            let (complete, proposal) = greedy_capacity_seed(
                by_id,
                target,
                max_splits,
                input_limit,
                allow_shrunk_final,
                allow_shared,
                first_only,
                probes.clone().filter(|(index, _, _, _)| *index != skip),
            );
            if !complete {
                Vec::new()
            } else if allow_shared {
                shared_capacity_orders(
                    by_id,
                    proposal,
                    first_only,
                    probes.clone().map(|(path, _, _, edges)| (path, edges)),
                )
            } else {
                vec![proposal]
            }
        };
        let disjoint_replacement = replacement.clone();
        let shared_orders = std::iter::once_with(move || {
            let mut batches = Vec::new();
            if shared_complete {
                batches.push(
                    shared_capacity_orders(
                        by_id,
                        shared,
                        first_only,
                        shared_probes.map(|(path, _, _, edges)| (path, edges)),
                    )
                    .into_iter(),
                );
            }
            for skip in shared_skipped {
                batches.push(replacement(skip, true).into_iter());
            }
            interleave_unique(batches)
        })
        .flatten();
        Box::new(
            complete
                .then_some(first)
                .into_iter()
                .map(|plan| Ok(CapacitySeed::Plan(plan)))
                .chain(
                    skipped
                        .into_iter()
                        .flat_map(move |skip| disjoint_replacement(skip, false))
                        .map(|plan| Ok(CapacitySeed::Plan(plan))),
                )
                .chain(bounded)
                .chain(shared_orders.map(|plan| Ok(CapacitySeed::Plan(plan)))),
        )
    })
    .flatten()
}

fn shared_capacity_orders<'a>(
    pools: &BTreeMap<&str, &'a Pool>,
    mut plan: Vec<(usize, BigUint)>,
    first_only: &[bool],
    probes: impl Iterator<Item = (usize, &'a [Edge])>,
) -> Vec<Vec<(usize, BigUint)>> {
    let mut first_unpinned = 0;
    if let Some(first) = plan
        .iter()
        .position(|(path, _)| first_only.get(*path) == Some(&true))
    {
        plan[..=first].rotate_right(1);
        first_unpinned = 1;
    }
    let original = (0..plan.len()).collect::<Vec<_>>();
    let mut reverse = original.clone();
    reverse[first_unpinned..].reverse();
    let mut orders = vec![original.clone()];
    if reverse != original {
        orders.push(reverse);
    }

    if plan.len() > 2 {
        let paths = plan.iter().map(|(path, _)| *path).collect::<BTreeSet<_>>();
        let access = probes
            .filter(|(path, _)| paths.contains(path))
            .map(|(path, edges)| {
                (
                    path,
                    xone_routing::route_state_access(edges, |id| pools.get(id).copied()),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut conflicts = Vec::new();
        for right in first_unpinned + 1..plan.len() {
            for left in first_unpinned..right {
                if access
                    .get(&plan[left].0)
                    .zip(access.get(&plan[right].0))
                    .is_some_and(|(a, b)| xone_routing::route_state_conflicts(a, b))
                {
                    conflicts.push((left, right));
                }
            }
        }
        let relative_order = |order: &[usize]| {
            let mut positions = vec![0; plan.len()];
            for (position, &route) in order.iter().enumerate() {
                positions[route] = position;
            }
            conflicts
                .iter()
                .map(|&(left, right)| positions[left] < positions[right])
                .collect::<Vec<_>>()
        };
        let mut seen = orders
            .iter()
            .map(|order| relative_order(order))
            .collect::<BTreeSet<_>>();
        // Move only routes whose ordering can change shared state. Each
        // move keeps the original quantities and every other leg's order.
        'variants: for (left, right) in conflicts.iter().copied() {
            for move_right_first in [true, false] {
                let mut moved = original.clone();
                if move_right_first {
                    moved[left..=right].rotate_right(1);
                } else {
                    moved[left..=right].rotate_left(1);
                }
                if seen.insert(relative_order(&moved)) {
                    orders.push(moved);
                    if orders.len() == MAX_SHARED_CAPACITY_ORDERS {
                        break 'variants;
                    }
                }
            }
        }
    }
    orders
        .into_iter()
        .map(|order| order.into_iter().map(|route| plan[route].clone()).collect())
        .collect()
}

fn interleave_unique<T: Clone + Ord>(mut batches: Vec<std::vec::IntoIter<T>>) -> Vec<T> {
    let mut proposals = Vec::new();
    let mut seen = BTreeSet::new();
    while !batches.is_empty() {
        batches.retain_mut(|batch| {
            if let Some(proposal) = batch.find(|plan| seen.insert(plan.clone())) {
                proposals.push(proposal);
            }
            batch.len() != 0
        });
    }
    proposals
}

fn greedy_capacity_seed<'a>(
    pools: &BTreeMap<&str, &'a Pool>,
    target: &Amount,
    max_splits: usize,
    input_limit: Option<&Amount>,
    allow_shrunk_final: bool,
    allow_shared: bool,
    first_only: &[bool],
    probes: impl Iterator<Item = (usize, &'a Amount, &'a Amount, &'a [Edge])>,
) -> (bool, Vec<(usize, BigUint)>) {
    let mut used_resources = BTreeMap::new();
    let mut remaining = target.0.clone();
    let mut used_input = BigUint::zero();
    let mut proposal = Vec::new();
    let mut shared = false;
    let mut has_first_only = false;
    for (index, capacity, input, edges) in probes {
        let requires_first = first_only.get(index).copied().unwrap_or(false);
        if capacity.0.is_zero()
            || (requires_first && has_first_only)
            || (proposal.is_empty() && capacity >= target)
            || (proposal.len() + 1 == max_splits && capacity.0 < remaining)
        {
            continue;
        }
        let resources = xone_routing::route_state_access(edges, |id| pools.get(id).copied());
        let conflicts = xone_routing::route_state_conflicts(&resources, &used_resources);
        if conflicts && !allow_shared {
            continue;
        }
        if let Some(limit) = input_limit {
            let next_input = &used_input + &input.0;
            if next_input > limit.0
                && !(allow_shrunk_final && capacity.0 > remaining && used_input < limit.0)
            {
                continue;
            }
            used_input = next_input;
        }
        let quantity = capacity.0.clone().min(remaining.clone());
        remaining -= &quantity;
        shared |= conflicts;
        has_first_only |= requires_first;
        proposal.push((index, quantity));
        if remaining.is_zero() {
            return (proposal.len() > 1 && (!allow_shared || shared), proposal);
        }
        if proposal.len() == max_splits {
            break;
        }
        for (resource, writes) in resources {
            *used_resources.entry(resource).or_insert(false) |= writes;
        }
    }
    (false, proposal)
}

#[test]
fn capacity_seed_can_skip_a_route_blocking_two_disjoint_shards() {
    let edge = |pool: &str| Edge {
        pool_id: pool.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "target".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let paths = [vec![edge("a"), edge("b")], vec![edge("a")], vec![edge("b")]];
    let half: Amount = "5".parse().unwrap();
    let target: Amount = "10".parse().unwrap();
    let seed = capacity_seeds(&BTreeMap::new(), &target, 2, Some(&target), false, &[], paths.iter().enumerate().map(
        |(index, path)| (index, &half, &half, path.as_slice()),
    ), || true).next();
    assert_eq!(seed, Some(vec![(1, 5u32.into()), (2, 5u32.into())]));
}

#[test]
fn capacity_seed_keeps_the_last_slot_for_a_shard_that_can_finish() {
    let paths = [vec![], vec![], vec![], vec![]];
    let amounts: Vec<Amount> = ["4", "1", "2", "7"]
        .into_iter()
        .map(|amount| amount.parse().unwrap())
        .collect();
    let target: Amount = "10".parse().unwrap();
    let probes = paths.iter().zip(&amounts).enumerate().map(|(index, (path, amount))| {
        (index, amount, amount, path.as_slice())
    });
    let seed = capacity_seeds(&BTreeMap::new(), &target, 2, None, false, &[], probes, || true).next();
    assert_eq!(seed, Some(vec![(0, 4u32.into()), (3, 6u32.into())]));
}

#[test]
fn capacity_seed_skips_multiple_conflicts_and_keeps_the_first_only_path_first() {
    let edge = |pool: &str| Edge {
        pool_id: pool.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "target".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let paths = [
        vec![edge("a"), edge("b"), edge("one")],
        vec![edge("a"), edge("b"), edge("two")],
        vec![edge("a")],
        vec![edge("b")],
    ];
    let target: Amount = "10".parse().unwrap();
    let large: Amount = "7".parse().unwrap();
    let half: Amount = "5".parse().unwrap();
    let volumes = [&large, &large, &half, &half];
    let probes = paths
        .iter()
        .zip(volumes)
        .enumerate()
        .map(|(index, (path, amount))| (index, amount, &half, path.as_slice()));
    let seed = capacity_seeds(
        &BTreeMap::new(),
        &target,
        2,
        Some(&target),
        false,
        &[false, false, false, true],
        probes,
        || true,
    )
    .next();
    assert_eq!(seed, Some(vec![(3, 5u32.into()), (2, 5u32.into())]));
}

#[test]
fn capacity_seed_results_preserve_hard_and_refinement_deadlines() {
    let target = Amount(10u32.into());
    let pools = BTreeMap::new();
    for code in ["BUDGET_EXHAUSTED", REFINEMENT_CUTOFF] {
        let mut seeds = capacity_seed_results(
            &pools,
            &target,
            2,
            None,
            false,
            &[],
            std::iter::empty(),
            move || Err(err(code)),
        );
        assert_eq!(seeds.next().unwrap().unwrap_err().0, code);
    }
}

#[test]
fn capacity_seed_results_lazily_stops_after_the_first_complete_plan() {
    use std::{cell::Cell, rc::Rc};

    let amounts = [Amount(6u32.into()), Amount(4u32.into())];
    let paths = [Vec::<Edge>::new(), Vec::new()];
    let pools = BTreeMap::new();
    let target = Amount(10u32.into());
    let checks = Rc::new(Cell::new(0));
    let observed = checks.clone();
    let mut seeds = capacity_seed_results(
        &pools,
        &target,
        2,
        None,
        false,
        &[],
        paths.iter().enumerate().map(|(index, path)| {
            (index, &amounts[index], &amounts[index], path.as_slice())
        }),
        move || {
            observed.set(observed.get() + 1);
            Ok(())
        },
    );
    assert!(matches!(seeds.next().unwrap().unwrap(), CapacitySeed::Plan(_)));
    // Initial, independent-greedy, and shared-greedy checks have run. The
    // bounded and shared-order stages remain untouched until their elements
    // are consumed.
    assert_eq!(checks.get(), 3);
}

#[test]
fn capacity_seed_truncation_keeps_later_shared_orders_available() {
    let edge = Edge {
        pool_id: "shared".into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "target".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let amounts = (0..129).map(|_| Amount(1u32.into())).collect::<Vec<_>>();
    let paths = amounts.iter().map(|_| vec![edge.clone()]).collect::<Vec<_>>();
    let target = Amount(2u32.into());
    let pools = BTreeMap::new();
    let mut seeds = capacity_seed_results(
        &pools,
        &target,
        2,
        None,
        false,
        &[],
        paths.iter().enumerate().map(|(index, path)| {
            (index, &amounts[index], &amounts[index], path.as_slice())
        }),
        || Ok(()),
    );
    let first = seeds.next().unwrap().unwrap();
    assert!(matches!(first, CapacitySeed::Truncated), "{first:?}");
    assert!(matches!(seeds.next().unwrap().unwrap(), CapacitySeed::Plan(_)));
}

#[test]
fn exact_out_capacity_seed_reduces_an_over_budget_terminal_after_overlapping_probes() {
    let edge = |pool: &str| Edge {
        pool_id: pool.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "target".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let amount = |value: u32| Amount(value.into());
    let paths = [
        (amount(90), amount(85), vec![edge("a"), edge("b"), edge("one")]),
        (amount(89), amount(84), vec![edge("a"), edge("b"), edge("two")]),
        (amount(60), amount(50), vec![edge("a")]),
        (amount(70), amount(110), vec![edge("b")]),
    ];
    let target = amount(100);
    let probes = paths.iter().enumerate().map(|(path, (output, input, edges))| {
        (path, output, input, edges.as_slice())
    });
    let seeds = capacity_seeds(
        &BTreeMap::new(), &target, 2, Some(&target), true, &[], probes, || true,
    ).collect::<Vec<_>>();
    assert!(seeds.contains(&vec![(2, 60u32.into()), (3, 40u32.into())]));
}

#[test]
fn shared_capacity_seeds_try_middle_first_with_the_same_atomic_amounts() {
    let edge = |pool: &str| Edge {
        pool_id: pool.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "target".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let paths = [
        [edge("shared"), edge("a")],
        [edge("shared"), edge("b")],
        [edge("shared"), edge("c")],
    ];
    let volumes = [47u32, 31, 22].map(|n| Amount(n.into()));
    let target = Amount(100u32.into());
    let pools = BTreeMap::new();
    let probes = || {
        paths
            .iter()
            .zip(&volumes)
            .enumerate()
            .map(|(path, (edges, amount))| (path, amount, amount, edges.as_slice()))
    };
    let middle_first = vec![
        (1, volumes[1].0.clone()),
        (0, volumes[0].0.clone()),
        (2, volumes[2].0.clone()),
    ];
    for max_input in [None, Some(&target)] {
        let proposals = capacity_seeds(
            &pools,
            &target,
            3,
            max_input,
            false,
            &[],
            probes(),
            || true,
        )
        .collect::<Vec<_>>();
        assert!(proposals.contains(&middle_first));
        assert_eq!(proposals.len(), 6);
        assert!(proposals.iter().all(|plan| {
            plan.iter()
                .all(|(route, amount)| amount == &volumes[*route].0)
        }));
    }

    let pinned = capacity_seeds(
        &pools,
        &target,
        3,
        Some(&target),
        false,
        &[false, true, false],
        probes(),
        || true,
    )
    .collect::<Vec<_>>();
    assert_eq!(pinned.len(), 2);
    assert!(pinned.iter().all(|plan| plan[0].0 == 1));
}

pub(super) fn on_grid<'a>(
    total: &Amount,
    parts: usize,
    amounts: impl IntoIterator<Item = &'a BigUint>,
) -> bool {
    let mut after = BigUint::zero();
    for amount in amounts {
        after += amount;
        if grid_boundary(total, parts, &after).is_none() {
            return false;
        }
    }
    after == total.0
}

fn grid_boundary(total: &Amount, parts: usize, after: &BigUint) -> Option<usize> {
    // Smallest boundary whose cumulative floor could reach this amount.
    let index = (after * parts + &total.0 - BigUint::one()) / &total.0;
    (&total.0 * &index / parts == *after).then(|| index.to_usize()).flatten()
}

pub(super) fn capacity_grid_plan(
    total: &Amount,
    parts: usize,
    seed: &[(usize, BigUint)],
) -> Option<Vec<(usize, usize)>> {
    let mut after = BigUint::zero();
    seed.iter()
        .map(|(path, amount)| {
            after += amount;
            grid_boundary(total, parts, &after).map(|index| (*path, index))
        })
        .collect()
}

pub(super) fn grid_widths(plan: &mut [(usize, usize)]) {
    let mut start = 0;
    for (_, boundary) in plan {
        let end = *boundary;
        *boundary = end - start;
        start = end;
    }
}

/// Probe one balanced amount per set of paths before repeating a topology.
/// Walking the path order at each stride includes plans without the first
/// route while preserving the ordinary search for additional execution orders.
pub(super) fn balanced_fee_plans(
    eligible: &[bool],
    parts: usize,
    max_splits: usize,
    limit: usize,
    mut order: impl FnMut(&mut [usize]) -> bool,
    mut can_probe: impl FnMut() -> Result<bool>,
) -> Result<Vec<Vec<(usize, usize)>>> {
    let paths = eligible
        .iter()
        .enumerate()
        .filter_map(|(index, &eligible)| eligible.then_some(index))
        .collect::<Vec<_>>();
    let mut plans = Vec::new();
    let mut topologies = BTreeSet::new();
    for stride in 1..paths.len() {
        for start in 0..paths.len() {
            if !can_probe()? {
                return Ok(plans);
            }
            let mut walk = Vec::new();
            for offset in 0..max_splits {
                let path = paths[(start + offset * stride) % paths.len()];
                if walk.contains(&path) {
                    break;
                }
                walk.push(path);
                let legs = walk.len();
                if legs < 2 {
                    continue;
                }
                let mut ordered = walk.clone();
                if !order(&mut ordered) {
                    break;
                }
                let mut topology = walk.clone();
                topology.sort_unstable();
                if topologies.insert(topology) {
                    plans.push(
                        ordered
                            .into_iter()
                            .enumerate()
                            .map(|(step, path)| (path, (step + 1) * parts / legs))
                            .collect(),
                    );
                    if plans.len() == limit {
                        return Ok(plans);
                    }
                }
            }
        }
    }
    Ok(plans)
}

pub(super) fn fee_probe_deadline(refine_until: Option<Instant>) -> Option<Instant> {
    let now = Instant::now();
    refine_until.map(|until| {
        now + until.saturating_duration_since(now)
            / crate::cost_scoring::FEE_TOPOLOGY_PROBE_TIME_DIVISOR
    })
}

pub(super) fn select_fee_topologies<A: Candidate>(
    mut seeds: Vec<(Vec<(usize, usize)>, A)>,
    limit: usize,
) -> Vec<(Vec<(usize, usize)>, A)> {
    seeds.sort_by(|(_, a), (_, b)| b.compare_raw(a));
    let mut selected = Vec::new();
    let mut covered = BTreeSet::new();
    while !seeds.is_empty() && selected.len() < limit {
        let index = if selected.is_empty() {
            0
        } else {
            seeds
                .iter()
                .enumerate()
                .max_by_key(|(index, (plan, _))| {
                    let new_routes = plan
                        .iter()
                        .filter(|(path, _)| !covered.contains(path))
                        .count();
                    (new_routes, std::cmp::Reverse(*index))
                })
                .map_or(0, |(index, _)| index)
        };
        let seed = seeds.remove(index);
        covered.extend(seed.0.iter().map(|(path, _)| *path));
        selected.push(seed);
    }
    selected
}

#[derive(Default)]
pub(super) struct GridReplays(HashSet<u128>);

impl GridReplays {
    pub(super) fn extend_key(key: u128, path: usize, point: usize) -> u128 {
        // Each leg has one byte for the path and one nonzero byte for its
        // width or cumulative boundary, so ordered plans have distinct keys.
        debug_assert!(path <= 255 && (1..=100).contains(&point));
        (key << 16) | ((path as u128) << 8) | point as u128
    }

    fn key(plan: &[(usize, usize)]) -> u128 {
        debug_assert!(plan.len() <= MAX_SPLITS);
        plan.iter().fold(0, |key, &(path, point)| Self::extend_key(key, path, point))
    }

    pub(super) fn contains_key(&self, key: u128) -> bool {
        self.0.contains(&key)
    }

    pub(super) fn contains(&self, plan: &[(usize, usize)]) -> bool {
        self.contains_key(Self::key(plan))
    }

    pub(super) fn insert(&mut self, plan: &[(usize, usize)]) {
        self.0.insert(Self::key(plan));
    }
}

pub(super) struct SplitGrid<'a> {
    pub total: &'a Amount,
    pub parts: usize,
    pub exhaustive: bool,
    pub completed: &'a GridReplays,
    pub uses_widths: bool,
}

impl SplitGrid<'_> {
    pub(super) fn covered(&self, plan: &[(usize, BigUint)]) -> bool {
        let Some(mut plan) = capacity_grid_plan(self.total, self.parts, plan) else {
            return false;
        };
        if self.uses_widths {
            grid_widths(&mut plan);
        }
        self.exhaustive || self.completed.contains(&plan)
    }
}

pub(super) fn early_split_neighbors(
    total: &Amount,
    parts: usize,
    center: &[(usize, BigUint)],
    initial_step: &BigUint,
    seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
) -> Vec<Vec<(usize, BigUint)>> {
    let mut step = initial_step.clone();
    while !step.is_zero() {
        let candidates = integer_split_neighbors(total, parts, center, &step, seen);
        if !candidates.is_empty() {
            return candidates;
        }
        step >>= 1;
    }
    Vec::new()
}

#[test]
fn early_split_neighbors_use_integer_amounts_outside_the_grid() {
    let total: Amount = "100".parse().unwrap();
    let center = vec![(0, 50u32.into()), (1, 50u32.into())];
    let mut seen = BTreeSet::new();
    let candidates = early_split_neighbors(&total, 4, &center, &25u32.into(), &mut seen);
    assert_eq!(
        candidates,
        vec![
            vec![(0, 38u32.into()), (1, 62u32.into())],
            vec![(0, 62u32.into()), (1, 38u32.into())],
        ],
    );
}

#[test]
fn grid_replays_distinguish_amounts_and_physical_order() {
    let mut replays = GridReplays::default();
    let plan = [(255, 25), (0, 75)];
    replays.insert(&plan);
    assert!(replays.contains(&plan));
    assert!(!replays.contains(&[(0, 75), (255, 25)]));
    assert!(!replays.contains(&[(255, 24), (0, 76)]));
    assert!(!replays.contains(&[(0, 75)]));
}

pub(super) fn integer_split_neighbors(
    total: &Amount,
    parts: usize,
    plan: &[(usize, BigUint)],
    step: &BigUint,
    seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
) -> Vec<Vec<(usize, BigUint)>> {
    seen.insert(plan.to_vec());
    let mut candidates = Vec::new();
    for (donor, (_, amount)) in plan.iter().enumerate() {
        if amount <= step {
            continue;
        }
        for recipient in 0..plan.len() {
            if donor == recipient {
                continue;
            }
            let mut candidate = plan.to_vec();
            candidate[donor].1 -= step;
            candidate[recipient].1 += step;
            if !on_grid(total, parts, candidate.iter().map(|(_, n)| n))
                && seen.insert(candidate.clone())
            {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

pub(super) fn split_route_replacements(
    grid: &SplitGrid<'_>,
    plan: &[(usize, BigUint)],
    alternatives: impl IntoIterator<Item = usize>,
    seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
    mut qualify: impl FnMut(&mut [(usize, BigUint)]) -> Result<bool>,
) -> Result<Vec<Vec<(usize, BigUint)>>> {
    let selected = plan.iter().map(|(path, _)| *path).collect::<BTreeSet<_>>();
    let mut candidates = Vec::new();
    for alternative in alternatives {
        if selected.contains(&alternative) {
            continue;
        }
        for replaced in 0..plan.len() {
            let mut candidate = plan.to_vec();
            candidate[replaced].0 = alternative;
            if !qualify(&mut candidate)? {
                continue;
            }
            if let Some(candidate) =
                novel_split_order(grid, candidate, alternative, seen)
            {
                candidates.push(candidate);
                if candidates.len() == MAX_LOCAL_SPLIT_ROUTE_REPLACEMENTS {
                    return Ok(candidates);
                }
            }
        }
    }
    Ok(candidates)
}

fn novel_split_order(
    grid: &SplitGrid<'_>,
    candidate: Vec<(usize, BigUint)>,
    pivot: usize,
    seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
) -> Option<Vec<(usize, BigUint)>> {
    if !grid.covered(&candidate) {
        return seen.insert(candidate.clone()).then_some(candidate);
    }
    if grid.total.0 <= BigUint::from(grid.parts) {
        return None;
    }
    // The exact amount was covered. Give this order one neighboring
    // off-grid allocation while preserving the total.
    let pivot = candidate.iter().position(|(path, _)| *path == pivot)?;
    let atom = BigUint::one();
    (0..candidate.len())
        .filter(|&other| other != pivot)
        .flat_map(|other| [(other, pivot), (pivot, other)])
        .filter(|&(donor, _)| candidate[donor].1 > atom)
        .map(|(donor, recipient)| {
            let mut adjusted = candidate.clone();
            adjusted[donor].1 -= &atom;
            adjusted[recipient].1 += &atom;
            adjusted
        })
        .find(|adjusted| {
            !on_grid(
                grid.total,
                grid.parts,
                adjusted.iter().map(|(_, amount)| amount),
            ) && seen.insert(adjusted.clone())
        })
}

pub(super) fn merge_split_route_neighbors(
    plan: &[(usize, BigUint)],
    seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
    mut qualify: impl FnMut(&mut [(usize, BigUint)]) -> Result<bool>,
) -> Result<Vec<Vec<(usize, BigUint)>>> {
    // Full single routes already compete under the single-route budget.
    if plan.len() < 3 {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    for (donor, (_, quantity)) in plan.iter().enumerate() {
        for recipient in (0..plan.len()).filter(|&recipient| recipient != donor) {
            let mut candidate = plan.to_vec();
            candidate[recipient].1 += quantity;
            candidate.remove(donor);
            if qualify(&mut candidate)? && seen.insert(candidate.clone()) {
                candidates.push(candidate);
            }
        }
    }
    Ok(candidates)
}

pub(super) fn split_topology(plan: &[(usize, BigUint)]) -> Vec<usize> {
    plan.iter().map(|&(path, _)| path).collect()
}

pub(super) fn split_refinement_evaluation_end(
    evaluated: usize,
    limit: usize,
    alternate: bool,
) -> usize {
    if alternate {
        evaluated + (limit - evaluated).div_ceil(2)
    } else {
        limit
    }
}

#[test]
fn split_refinement_preserves_evaluations_for_alternate_topologies() {
    assert_eq!(split_refinement_evaluation_end(7, 16, true), 12);
    assert_eq!(split_refinement_evaluation_end(12, 16, true), 14);
    assert_eq!(split_refinement_evaluation_end(14, 16, false), 16);
    assert_eq!(split_refinement_evaluation_end(15, 16, true), 16);
}

pub(super) fn expand_split_route_neighbors(
    plan: &[(usize, BigUint)],
    max_splits: usize,
    alternatives: impl IntoIterator<Item = usize>,
    seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
    mut qualify: impl FnMut(&mut [(usize, BigUint)]) -> Result<bool>,
) -> Result<Vec<Vec<(usize, BigUint)>>> {
    if plan.len() >= max_splits {
        return Ok(Vec::new());
    }
    let selected = plan.iter().map(|(path, _)| *path).collect::<BTreeSet<_>>();
    let mut candidates = Vec::new();
    for path in alternatives.into_iter().filter(|path| !selected.contains(path)) {
        for (donor, (_, quantity)) in plan.iter().enumerate() {
            if quantity <= &BigUint::one() {
                continue;
            }
            let half = quantity >> 1usize;
            let quarter = &half >> 1usize;
            for amount in [half, quarter, BigUint::one()].iter().filter(|amount| !amount.is_zero()) {
                for position in [donor, donor + 1] {
                    let mut candidate = plan.to_vec();
                    candidate[donor].1 -= amount;
                    candidate.insert(position, (path, amount.clone()));
                    if qualify(&mut candidate)? && seen.insert(candidate.clone()) {
                        candidates.push(candidate);
                        if candidates.len() == MAX_LOCAL_SPLIT_EXPANSIONS {
                            return Ok(candidates);
                        }
                    }
                }
            }
        }
    }
    Ok(candidates)
}

pub(super) fn shared_split_order_neighbors<'a>(
    grid: &SplitGrid<'_>,
    plan: &[(usize, BigUint)],
    pools: &'a [Pool],
    edges: impl Fn(usize) -> &'a [Edge],
    seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
    mut qualify: impl FnMut(&mut [(usize, BigUint)]) -> Result<bool>,
) -> Result<Vec<Vec<(usize, BigUint)>>> {
    let pools = pools
        .iter()
        .map(|pool| (pool.pool_id.as_str(), pool))
        .collect::<BTreeMap<_, _>>();
    let access = plan
        .iter()
        .map(|&(path, _)| {
            xone_routing::route_state_access(edges(path), |id| pools.get(id).copied())
        })
        .collect::<Vec<_>>();
    let mut candidates = Vec::new();
    for right in 1..plan.len() {
        for left in (0..right).rev() {
            if !xone_routing::route_state_conflicts(&access[left], &access[right]) {
                continue;
            }
            let mut candidate = plan.to_vec();
            candidate.swap(left, right);
            if !qualify(&mut candidate)?
                || candidate
                    .iter()
                    .map(|(path, _)| path)
                    .eq(plan.iter().map(|(path, _)| path))
            {
                continue;
            }
            if let Some(candidate) =
                novel_split_order(grid, candidate, plan[right].0, seen)
            {
                candidates.push(candidate);
            }
        }
    }
    Ok(candidates)
}

#[test]
fn split_expansion_places_new_route_on_both_sides_of_donor() {
    let plan = [(0, 5u64.into()), (1, 1u64.into())];
    let mut seen = BTreeSet::new();
    let candidates =
        expand_split_route_neighbors(&plan, 3, [0, 2], &mut seen, |_| Ok(true)).unwrap();
    assert!(candidates.contains(&vec![(0, 3u64.into()), (2, 2u64.into()), (1, 1u64.into())]));
    assert!(candidates.contains(&vec![(2, 2u64.into()), (0, 3u64.into()), (1, 1u64.into())]));
    assert!(candidates.iter().all(|candidate| candidate.len() == 3
        && candidate.iter().map(|(_, n)| n).sum::<BigUint>() == BigUint::from(6u64)));
    assert!(expand_split_route_neighbors(&plan, 2, [2], &mut seen, |_| Ok(true))
        .unwrap()
        .is_empty());
}

#[test]
fn merge_split_neighbors_preserve_total_and_survivor_order() {
    let total = Amount(BigUint::from(20u64));
    let plan = [(0, 5u64.into()), (1, 6u64.into()), (2, 9u64.into())];
    let mut seen = BTreeSet::new();
    let candidates = merge_split_route_neighbors(&plan, &mut seen, |_| Ok(true)).unwrap();

    assert!(candidates.contains(&vec![(0, 14u64.into()), (1, 6u64.into())]));
    assert!(candidates.contains(&vec![(0, 5u64.into()), (1, 15u64.into())]));
    assert!(candidates.len() <= plan.len() * (plan.len() - 1));
    for candidate in candidates {
        assert_eq!(candidate.len(), 2);
        assert!(candidate[0].0 < candidate[1].0);
        assert_eq!(
            candidate.iter().map(|(_, amount)| amount).sum::<BigUint>(),
            total.0
        );
    }
}

#[test]
fn split_order_neighbors_only_move_routes_with_shared_state() {
    let edge = |pool: &str| Edge {
        pool_id: pool.to_owned(),
        protocol: "uniswap-v2".into(),
        zero_for_one: true,
        to: "B".into(),
        from_token: None,
        orca_two_hop: false,
    };
    let routes = [vec![edge("a")], vec![edge("a"), edge("b")], vec![edge("c")]];
    let plan = [
        (0, BigUint::from(9u8)),
        (1, BigUint::from(7u8)),
        (2, BigUint::from(4u8)),
    ];
    let total = Amount(BigUint::from(20u8));
    let candidates = shared_split_order_neighbors(
        &SplitGrid {
            total: &total,
            parts: 4,
            exhaustive: true,
            completed: &GridReplays::default(),
            uses_widths: true,
        },
        &plan,
        &[],
        |index| &routes[index],
        &mut BTreeSet::new(),
        |_| Ok(true),
    )
    .unwrap();
    assert_eq!(
        candidates,
        vec![vec![plan[1].clone(), plan[0].clone(), plan[2].clone()]]
    );

    let total = Amount(BigUint::from(3u8));
    let center = [(0, BigUint::from(1u8)), (1, BigUint::from(2u8))];
    let mut completed = GridReplays::default();
    completed.insert(&[(0, 1), (1, 3)]);
    let grid = SplitGrid {
        total: &total,
        parts: 3,
        exhaustive: false,
        completed: &completed,
        uses_widths: false,
    };
    let candidates = shared_split_order_neighbors(
        &grid,
        &center,
        &[],
        |index| &routes[index],
        &mut BTreeSet::new(),
        |_| Ok(true),
    )
    .unwrap();
    assert_eq!(candidates, vec![vec![center[1].clone(), center[0].clone()]]);
}

#[test]
fn split_replacements_preserve_total_and_apply_order_before_grid_check() {
    let total = Amount(BigUint::from(20u8));
    let plan = [(0, BigUint::from(10u8)), (1, BigUint::from(10u8))];
    let candidates = split_route_replacements(
        &SplitGrid {
            total: &total,
            parts: 4,
            exhaustive: true,
            completed: &GridReplays::default(),
            uses_widths: true,
        },
        &plan,
        [0, 2, 3],
        &mut BTreeSet::new(),
        |candidate| {
            if candidate.iter().any(|(path, _)| *path == 3) {
                return Ok(false);
            }
            if candidate[1].0 == 2 {
                candidate.rotate_right(1);
            }
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(candidates.len(), 2);
    for candidate in candidates {
        assert_eq!(candidate[0].0, 2);
        assert_ne!(candidate[1].0, 2);
        assert_eq!(&candidate[0].1 + &candidate[1].1, total.0);
        assert!(!on_grid(
            &total,
            4,
            candidate.iter().map(|(_, quantity)| quantity)
        ));
    }
}

#[test]
fn truncated_grid_preserves_an_unreplayed_replacement_at_atomic_amounts() {
    let total = Amount(BigUint::from(3u8));
    let center = [(0, 1u8.into()), (1, 2u8.into())];
    for (uses_widths, end) in [(true, 2), (false, 3)] {
        let mut completed = GridReplays::default();
        completed.insert(&[(2, 1), (1, end)]);
        let grid = SplitGrid {
            total: &total,
            parts: 3,
            exhaustive: false,
            completed: &completed,
            uses_widths,
        };
        let candidates =
            split_route_replacements(&grid, &center, [2], &mut BTreeSet::new(), |_| Ok(true))
                .unwrap();
        assert_eq!(candidates, vec![vec![(0, 1u8.into()), (2, 2u8.into())]]);
    }
}

struct ReserveSplitRoute<'a> {
    index: usize,
    edges: &'a [Edge],
    pools: BTreeSet<&'a str>,
    reserve_only: bool,
    has_reserve: bool,
}

fn select_reserve_split_routes<'a, 'b>(
    ordered: &[&'a ReserveSplitRoute<'b>],
    reserve_only: bool,
    omit: Option<usize>,
    can_continue: impl Fn() -> bool,
) -> (Vec<&'a ReserveSplitRoute<'b>>, Vec<(usize, usize)>) {
    let mut owners = BTreeMap::new();
    let mut conflicts = BTreeMap::new();
    let mut selected = Vec::new();
    for &route in ordered.iter().take_while(|_| can_continue()) {
        if omit == Some(route.index) || reserve_only && !route.reserve_only {
            continue;
        }
        let blockers = route
            .pools
            .iter()
            .filter_map(|pool| owners.get(pool).copied())
            .collect::<BTreeSet<_>>();
        if !blockers.is_empty() {
            for blocker in blockers {
                *conflicts.entry(blocker).or_insert(0) += 1;
            }
            continue;
        }
        if selected.len() < MAX_CURVES {
            owners.extend(route.pools.iter().map(|&pool| (pool, route.index)));
            selected.push(route);
        }
    }
    selected.sort_by_key(|route| route.index);
    (selected, conflicts.into_iter().collect())
}

#[cfg(test)]
mod dense_tests;

// Index chunks of prior routes in encounter order. Each bit describes one
// route, regardless of its (possibly sparse) index in the request.
#[derive(Default)]
struct SharedCurveMask<'a> {
    owners: BTreeMap<&'a str, u64>,
    aligned: BTreeMap<(usize, &'a Edge), u64>,
}

impl<'a> SharedCurveMask<'a> {
    fn insert(&mut self, edges: &'a [Edge], quantity: Quantity, bit: u64) {
        for (i, edge) in edges.iter().enumerate() {
            let depth = match quantity {
                Quantity::Input => edges.len() - 1 - i,
                Quantity::Output => i,
            };
            *self.owners.entry(&edge.pool_id).or_default() |= bit;
            *self.aligned.entry((depth, edge)).or_default() |= bit;
        }
    }

    fn compatible(&self, edges: &[Edge], quantity: Quantity) -> u64 {
        let mut common = u64::MAX;
        let mut possible = u64::MAX;
        for depth in 0..edges.len() {
            let edge = match quantity {
                Quantity::Input => &edges[edges.len() - 1 - depth],
                Quantity::Output => &edges[depth],
            };
            common &= self.aligned.get(&(depth, edge)).copied().unwrap_or(0);
            // Each route uses a pool at most once. After divergence any
            // shared physical pool lies in both branches, even at a
            // different depth or with the opposite direction.
            let owners = self.owners.get(edge.pool_id.as_str()).copied().unwrap_or(0);
            possible &= !owners | common;
            if possible == 0 {
                break;
            }
        }
        possible & !common
    }
}

#[derive(Default)]
struct SharedCurveGroup<'a> {
    routes: Vec<&'a ReserveSplitRoute<'a>>,
    masks: Vec<SharedCurveMask<'a>>,
}

impl<'a> SharedCurveGroup<'a> {
    const WORD: usize = u64::BITS as usize;

    fn push(&mut self, route: &'a ReserveSplitRoute<'a>, quantity: Quantity) {
        // Small groups typically fill the pair budget before an index
        // would pay for itself. Build it only if the scan continues.
        const INDEX_AT: usize = 8;
        self.routes.push(route);
        if self.routes.len() == INDEX_AT {
            let mut mask = SharedCurveMask::default();
            for (i, prior) in self.routes.iter().enumerate() {
                mask.insert(prior.edges, quantity, 1 << i);
            }
            self.masks.push(mask);
        } else if self.routes.len() > INDEX_AT {
            let i = self.routes.len() - 1;
            if i % Self::WORD == 0 {
                self.masks.push(SharedCurveMask::default());
            }
            self.masks[i / Self::WORD].insert(route.edges, quantity, 1 << (i % Self::WORD));
        }
    }

    fn candidates<'b>(
        &'b self,
        edges: &'b [Edge],
        quantity: Quantity,
    ) -> impl Iterator<Item = &'a ReserveSplitRoute<'a>> + 'b {
        self.routes.chunks(Self::WORD).enumerate().flat_map(move |(i, chunk)| {
            let occupied = u64::MAX >> (Self::WORD - chunk.len());
            let mut bits = self.masks.get(i).map_or(occupied, |mask| {
                occupied & mask.compatible(edges, quantity)
            });
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let pos = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(chunk[pos])
            })
        })
    }
}

/// Prefer shared segments opposite the specified side. Then try shared
/// prefixes for ExactIn and suffixes for ExactOut within the same pair cap.
/// The index orientation selects which end to strip; quantity always
/// describes the requested trade. Both passes require ordered replay.
fn shared_curve_batches(
    index: &constant_product_bound::PoolIndex<'_>,
    routes: &[ReserveSplitRoute<'_>],
    total: &Amount,
    parts: usize,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Vec<std::vec::IntoIter<Vec<(usize, BigUint)>>> {
    let mut batches = Vec::new();
    let mut remaining = MAX_SHARED_CURVE_PAIRS;
    let reverse = match quantity {
        Quantity::Input => Quantity::Output,
        Quantity::Output => Quantity::Input,
    };
    for (mapped, orientation) in [(false, quantity), (true, reverse)] {
        let mut groups = BTreeMap::<_, SharedCurveGroup<'_>>::new();
        for right in routes {
            if !can_continue() {
                return batches;
            }
            if !right.reserve_only || right.edges.len() < 2 {
                continue;
            }
            let key = match orientation {
                Quantity::Input => &right.edges[right.edges.len() - 1],
                Quantity::Output => &right.edges[0],
            };
            let group = groups.entry(key.pool_id.as_str()).or_default();
            for left in group.candidates(right.edges, orientation) {
                if !can_continue() {
                    return batches;
                }
                let common = match orientation {
                    Quantity::Input => left.edges.iter().rev().zip(right.edges.iter().rev())
                        .take_while(|(l, r)| l == r)
                        .count(),
                    Quantity::Output => left.edges.iter().zip(right.edges)
                        .take_while(|(l, r)| l == r)
                        .count(),
                };
                let branches = [left, right].map(|route| match orientation {
                    Quantity::Input => &route.edges[..route.edges.len() - common],
                    Quantity::Output => &route.edges[common..],
                });
                if common == 0 || !independent_paths_indexed(index.pools_by_id(), branches.into_iter()) {
                    continue;
                }
                remaining -= 1;
                let segment = mapped.then(|| match orientation {
                    Quantity::Input => &right.edges[right.edges.len() - common..],
                    Quantity::Output => &right.edges[..common],
                });
                let active = v3_rounding::active_shared_starts(
                    index, branches, segment, total, quantity, &can_continue,
                );
                let reserve = index.shared_branch_starts(
                    branches, segment, total, quantity, &can_continue,
                );
                // Try both execution orders before either adjacent atom.
                // Identical starts need only one batch; interleave_unique
                // removes partial overlaps with the window-based fallback.
                let reserve = reserve.filter(|starts| Some(starts) != active.as_ref());
                let orders = |[a, b]: [BigUint; 2]| [(left, right, a), (right, left, b)];
                let mut batch = Vec::new();
                let starts = active.into_iter().flatten().flat_map(orders)
                    .take(MAX_V3_ACTIVE_SHARED_PROPOSALS)
                    .chain(reserve.into_iter().flatten().flat_map(orders));
                for (first, second, amount) in starts {
                    if amount.is_zero() || amount >= total.0 {
                        continue;
                    }
                    let remainder = &total.0 - &amount;
                    let plan = vec![(first.index, amount), (second.index, remainder)];
                    if !on_grid(total, parts, plan.iter().map(|(_, n)| n)) {
                        batch.push(plan);
                    }
                }
                if !batch.is_empty() {
                    batches.push(batch.into_iter());
                }
                if remaining == 0 {
                    return batches;
                }
            }
            group.push(right, orientation);
        }
    }
    batches
}

pub(super) fn off_grid_proposals<'a>(
    pools: &[Pool],
    paths: impl Iterator<Item = (usize, &'a [Edge])>,
    total: &Amount,
    limits: OptimizationLimits,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    if total.0 <= BigUint::from(limits.parts) || limits.max_splits < 2 || !can_continue() {
        return Vec::new();
    }
    // Retain independent candidates with a usable reserve or linear model.
    let Some(index) = constant_product_bound::PoolIndex::new(pools) else {
        return Vec::new();
    };
    let by_id = index.pools_by_id();
    let mut base_legs = Vec::new();
    let candidates = paths
        .take_while(|_| can_continue())
        .filter_map(|(position, edges)| {
            // Context pools are intentionally excluded from the independent
            // reserve bound. Carry their direct legs only as replay proposals.
            if let [edge] = edges {
                if base_legs.len() < MAX_CURVES {
                    if let Some(leg) = v3_rounding::base_leg(by_id, edge) {
                        base_legs.push((position, leg));
                    }
                }
            }
            if edges.is_empty() {
                return None;
            }
            let (reserve_only, has_reserve) = edges.iter().try_fold((true, false), |(reserve_only, has_reserve), edge| {
                let pool = by_id.get(edge.pool_id.as_str())?;
                if !isolated_pool_accounting(pool) || transfers_managed_bpt(pool, by_id) {
                    return None;
                }
                let reserve = index.split_edge_uses_reserves(edge)?;
                Some((reserve_only && reserve, has_reserve || reserve))
            })?;
            let pools = edges.iter().map(|edge| edge.pool_id.as_str()).collect::<BTreeSet<_>>();
            (pools.len() == edges.len()).then_some(ReserveSplitRoute {
                index: position,
                edges,
                pools,
                reserve_only,
                has_reserve,
            })
        })
        .collect::<Vec<_>>();
    let ranked = candidates.iter().collect::<Vec<_>>();
    let mut reserves_first = ranked.clone();
    reserves_first.sort_by_key(|route| !route.has_reserve);
    let mut tried_subsets = BTreeSet::new();
    let mut batches = Vec::new();
    let (contexts, standard): (Vec<_>, Vec<_>) = base_legs.into_iter()
        .partition(|(_, (pool, _))| pool.protocol == xone_domain::slipstream_context::PROFILE);
    for (a, b) in contexts.into_iter()
        .flat_map(|a| standard.iter().map(move |&b| (a, b)))
        .take(MAX_CURVES)
    {
        if !can_continue() {
            return interleave_unique(batches);
        }
        let (left, right) = if a.0 < b.0 { (a, b) } else { (b, a) };
        let mut batch = v3_rounding::base_pair(left, right, &total.0, quantity, &can_continue);
        batch.retain(|plan| !on_grid(total, limits.parts, plan.iter().map(|(_, n)| n)));
        if !batch.is_empty() {
            batches.push(batch.into_iter());
        }
    }
    let mut propose = |selected: Vec<&ReserveSplitRoute<'_>>| {
        let paths = || selected.iter().map(|route| route.edges);
        if selected.len() < 2
            || !tried_subsets.insert(selected.iter().map(|route| route.index).collect::<Vec<_>>())
            || !independent_paths_indexed(by_id, paths())
        {
            return;
        }
        let mut batch = Vec::new();
        let proposals = index.reserve_split_proposals(
            paths(),
            total,
            quantity,
            limits.max_splits,
            &can_continue,
        );
        let active = if selected.len() == 2 && selected.iter().all(|route| {
            matches!(route.edges, [edge] if v3_rounding::ordinary_v3(edge))
        }) {
            v3_rounding::direct_pair(
                by_id, &selected, &total.0, proposals.first().map(Vec::as_slice), quantity, &can_continue,
            )
        } else {
            v3_rounding::active_routes(
                &index, &selected, &total.0, quantity, limits.max_splits, &can_continue,
            )
        };
        // interleave_unique removes any overlap with the reserve fallback.
        for proposal in active.into_iter().chain(proposals) {
            if on_grid(
                total,
                limits.parts,
                proposal.iter().map(|(_, amount)| amount),
            ) {
                continue;
            }
            batch.push(
                proposal.into_iter().map(|(i, amount)| (selected[i].index, amount)).collect::<Vec<_>>(),
            );
        }
        if !batch.is_empty() {
            batches.push(batch.into_iter());
        }
    };
    // Try both rank orders so a linear path cannot reserve every pool that
    // can also form a curved route. Deduplicate their identical subsets.
    let passes = [(&ranked, true), (&ranked, false), (&reserves_first, false)];
    let mut retries = Vec::new();
    for (pass, (ordered, reserve_only)) in passes.iter().enumerate() {
        let (selected, blockers) =
            select_reserve_split_routes(ordered, *reserve_only, None, &can_continue);
        retries.extend(blockers.into_iter().map(|(path, count)| (count, pass, path)));
        propose(selected);
    }
    // Omit a route that blocked other retained routes, even if it was the
    // only route in the initial subset. Prefer omissions that free more
    // routes and keep tie breaking deterministic.
    retries.sort_by_key(|&(count, pass, path)| (std::cmp::Reverse(count), pass, path));
    let mut omitted = BTreeSet::new();
    for (_, pass, path) in retries.into_iter()
        .filter(|&(_, _, path)| omitted.insert(path))
        .take(MAX_OFF_GRID_CONFLICT_RETRIES)
        .take_while(|_| can_continue())
    {
        let (ordered, reserve_only) = passes[pass];
        let (selected, _) =
            select_reserve_split_routes(ordered, reserve_only, Some(path), &can_continue);
        propose(selected);
    }
    if total.0 > BigUint::from(MAX_SHARED_PAIR_ATOMS) {
        batches.extend(shared_curve_batches(
            &index, &candidates, total, limits.parts, quantity, &can_continue,
        ));
    }
    // Give each subset one candidate before pricing more variants of any
    // subset. The caller applies the same complete replay budget to all.
    interleave_unique(batches)
}

#[test]
fn off_grid_proposals_skip_a_route_that_blocks_two_independent_paths() {
    let snapshot: xone_domain::Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let pool = |id: u8, sell: &str, buy: &str| {
        let mut pool = snapshot.pools[0].clone();
        pool.pool_id = format!("0x{id:040x}");
        pool.token0 = sell.into();
        pool.token1 = buy.into();
        pool.reserve0 = Amount(1_000u64.into());
        pool.reserve1 = Amount(2_000u64.into());
        pool
    };
    let pools = [pool(1, "A", "B"), pool(2, "B", "C"), pool(3, "B", "C"), pool(4, "A", "B")];
    let edge = |index: usize| Edge {
        pool_id: pools[index].pool_id.clone(),
        protocol: pools[index].protocol.clone(),
        from_token: None,
        to: pools[index].token1.clone(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let paths = [[edge(0), edge(1)], [edge(0), edge(2)], [edge(3), edge(1)]];
    let limits = OptimizationLimits { parts: 3, max_splits: 2, max_evaluations: 64 };
    for (quantity, quantity_per_route) in [(Quantity::Input, 51u64), (Quantity::Output, 54u64)] {
        let target = Amount((2 * quantity_per_route).into());
        let candidates = off_grid_proposals(
            &pools,
            paths.iter().enumerate().map(|(index, path)| (index, path.as_slice())),
            &target,
            limits,
            quantity,
            || true,
        );
        let shard = BigUint::from(quantity_per_route);
        assert!(candidates.contains(&vec![(1, shard.clone()), (2, shard)]));
    }
}

#[derive(PartialEq, Eq)]
pub struct OptimizationResult {
    pub allocation: Allocation,
    /// False when allocation is only a mathematical input to a shared executor.
    pub ordered_execution_available: bool,
    /// Ordered split bases for competing shared-pool execution templates.
    pub shared_split_candidates: Vec<Allocation>,
    /// Best feasible single route by gross output in this evaluated set.
    pub single_route_baseline: Option<Allocation>,
    pub single_route_evaluations: usize,
    pub evaluations: usize,
    pub budget_exhausted: bool,
    /// Allocation work was cut by its own limit, independently of pricing or time.
    pub allocation_limit_hit: bool,
    pub refinement_deadline_hit: bool,
    /// Every ordered allocation on the declared integer grid was considered.
    /// This does not establish an optimum between grid points or outside paths.
    pub grid_exhaustive: bool,
    pub used_independent_grid: bool,
    pub independent_grid_evaluations: usize,
    /// Proof of the retained-scope gross objective when it ended refinement.
    pub attained_amount_bound: Option<Bound>,
    pub off_grid_evaluations: usize,
    pub off_grid_pending: usize,
    pub selected_outside_grid: bool,
}

struct Solver<'a, 's, 'e> {
    pools: &'a [Pool],
    paths: &'a [PathQuote],
    primary_count: usize,
    can_split: Vec<bool>,
    input: &'a Amount,
    cost: &'a Amount,
    limits: OptimizationLimits,
    execution: AllocationExecution<'a>,
    prepared: Option<&'a xone_routing::PreparedExactInSnapshot>,
    prepared_error: Option<xone_domain::Error>,
    evaluations: usize,
    off_grid_evaluations: usize,
    best: Option<Allocation>,
    best_splits: SplitLeaders<Allocation>,
    shared_splits: SplitLeaders<Allocation>,
    exhausted: bool,
    scorer: Option<&'s mut Scorer<'e, Allocation>>,
}

impl Solver<'_, '_, '_> {
    fn seed_fee_topologies(
        &mut self,
        count: usize,
        grid_splits: usize,
        completed: &mut GridReplays,
    ) -> Result<usize> {
        if grid_splits < 2 {
            return Ok(0);
        }
        let Some((probe_limit, fee_limit)) = self.scorer.as_ref().and_then(|scorer| {
            scorer.fee_topology_limits(count, self.evaluations, self.limits.max_evaluations)
        }) else {
            return Ok(0);
        };
        let deadline = fee_probe_deadline(self.execution.refinement_until);
        let plans = balanced_fee_plans(
            &self.can_split,
            self.limits.parts,
            grid_splits,
            probe_limit,
            |_| true,
            || {
                self.check_time()?;
                Ok(deadline.is_none_or(|until| Instant::now() < until))
            },
        )?;
        let mut seeds = Vec::new();
        let before = self.evaluations;
        for mut plan in plans {
            self.check_time()?;
            if deadline.is_some_and(|until| Instant::now() >= until) {
                break;
            }
            grid_widths(&mut plan);
            if !completed.contains(&plan) {
                let evaluation = self.evaluations;
                let replay = self.replay_grid_plan(&plan);
                if let Some(scorer) = &mut self.scorer {
                    scorer.fee_topology_probes += self.evaluations - evaluation;
                }
                if let Some((allocation, true)) = replay? {
                    seeds.push((plan, allocation));
                }
            }
        }
        let probes = self.evaluations - before;
        let mut offered = 0;
        for (plan, allocation) in select_fee_topologies(seeds, fee_limit) {
            self.check_time()?;
            if let Some(scorer) = &mut self.scorer {
                scorer.fee_topology_candidates += 1;
            }
            self.offer_candidate(&allocation)?;
            completed.insert(&plan);
            offered += 1;
        }
        // Unpriced probes remain available for the normal grid search.
        Ok(probes - offered)
    }

    fn has_proposal(&self) -> bool {
        self.best.is_some() || self.shared_splits.iter().next().is_some()
    }

    fn check_time(&self) -> Result<()> {
        self.execution.check(self.has_proposal())
    }

    fn attained_bound(&self) -> Result<Option<Bound>> {
        let Some(best) = &self.best else {
            return Ok(None);
        };
        self.execution.attained_bound(
            self.pools,
            self.paths.iter().map(|path| path.edges.as_slice()),
            Objective::ExactIn {
                input: self.input,
                selected_output: &best.gross_buy_amount,
            },
        )
    }

    fn evaluate(&mut self, proposals: &[(usize, usize)]) -> Result<Option<Allocation>> {
        self.check_time()?;
        self.replay(proposals)
    }

    fn replay(&mut self, proposals: &[(usize, usize)]) -> Result<Option<Allocation>> {
        let Some((allocation, complete)) = self.replay_grid_plan(proposals)? else {
            return Ok(None);
        };
        Ok((!complete || self.offer_candidate(&allocation)?).then_some(allocation))
    }

    fn replay_grid_plan(&mut self, proposals: &[(usize, usize)]) -> Result<Option<(Allocation, bool)>> {
        if proposals.len() > 1 && self.has_funded_trident(proposals.iter().map(|&(index, _)| index)) {
            return Ok(None);
        }
        if self.evaluations >= self.limits.max_evaluations {
            self.exhausted = true;
            return Ok(None);
        }
        self.evaluations += 1;
        let mut used = 0;
        let mut routes = Vec::with_capacity(proposals.len());
        // Cumulative boundaries distribute every atomic-unit remainder exactly.
        for &(index, units) in proposals {
            let before = &self.input.0 * used / self.limits.parts;
            used += units;
            let after = &self.input.0 * used / self.limits.parts;
            if after == before {
                return Ok(None);
            }
            routes.push(AllocatedRoute {
                path: self.paths[index].clone(),
                amount_in: Amount::checked(after - before)?,
                amount_out: Amount::zero(),
            });
        }
        let complete = used == self.limits.parts;
        Ok(self.quote_routes(routes.iter().map(super::input_leg), complete)?.map(|allocation| (allocation, complete)))
    }

    fn has_funded_trident(&self, mut paths: impl Iterator<Item = usize>) -> bool {
        paths.any(|index| !self.can_split[index])
    }

    fn quote_routes<'a>(
        &self,
        routes: impl ExactSizeIterator<Item = super::InputLeg<'a>> + Clone,
        complete: bool,
    ) -> Result<Option<Allocation>> {
        if self.prepared_error.is_some() {
            return Ok(None);
        }
        match evaluate_allocation_context_prepared(
            self.pools,
            routes,
            self.cost,
            self.execution.runtime.funds,
            complete,
            self.prepared,
        ) {
            Ok(allocation) => Ok(Some(allocation)),
            Err(error) if matches!(error.0.as_str(), "TRAVERSAL_BUDGET_EXHAUSTED" | "BUDGET_EXHAUSTED") => {
                Err(error)
            }
            Err(_) => Ok(None),
        }
    }

    fn offer_candidate(&mut self, allocation: &Allocation) -> Result<bool> {
        let has_supplement = self.has_supplement(allocation);
        let admission = if let Some(scorer) = &mut self.scorer {
            let unavailable = scorer.unavailable_count();
            let admission = scorer.consider(allocation)?;
            self.execution.check_deadline()?;
            if has_supplement && scorer.unavailable_count() > unavailable {
                scorer.mark_supplement_unavailable();
                return Ok(false);
            }
            admission
        } else {
            Admission::Ordered
        };
        if admission != Admission::Rejected && self.execution.refinement_until.is_some() && allocation.routes.len() > 1
            && crate::shared_v2::shares_pool(allocation.routes.iter().map(|route| route.path.edges.as_slice())) {
            // A shared executor can use a mathematically valid ordered basis
            // whose standalone execution cannot bind to the ordered executor.
            self.shared_splits.consider(
                allocation,
                |left, right| Self::compare_allocations(left, right, self.cost),
                Candidate::same_split_topology,
            );
        }
        if admission != Admission::Ordered {
            return Ok(false);
        }
        if self.execution.refinement_until.is_some() && allocation.routes.len() > 1 {
            self.best_splits.consider(
                allocation,
                |left, right| Self::compare_allocations(left, right, self.cost),
                Candidate::same_split_topology,
            );
        }
        if self.best.as_ref().is_none_or(|best| self.improves(allocation, best)) {
            self.best = Some(allocation.clone());
        }
        Ok(true)
    }

    fn has_supplement(&self, allocation: &Allocation) -> bool {
        self.primary_count < self.paths.len() && allocation.routes.iter().any(|route| {
            self.paths[self.primary_count..]
                .iter()
                .any(|path| path.edges == route.path.edges)
        })
    }

    fn improves(&self, candidate: &Allocation, best: &Allocation) -> bool {
        Self::compare_allocations(candidate, best, self.cost).is_gt()
    }

    fn compare_allocations(
        candidate: &Allocation,
        best: &Allocation,
        activation_cost: &Amount,
    ) -> std::cmp::Ordering {
        candidate
            .signed_net_buy_amount(activation_cost)
            .cmp(&best.signed_net_buy_amount(activation_cost))
            .then_with(|| compare_exact_in_gross(candidate, best))
    }

    fn off_grid_candidates(&self, splits: usize) -> Result<Vec<Vec<(usize, BigUint)>>> {
        self.check_time()?;
        let candidates = off_grid_proposals(
            self.pools,
            self.paths.iter().enumerate().filter_map(|(index, path)| {
                self.can_split[index].then_some((index, path.edges.as_slice()))
            }),
            self.input,
            OptimizationLimits {
                max_splits: splits,
                ..self.limits
            },
            Quantity::Input,
            || self.check_time().is_ok(),
        );
        self.check_time()?;
        Ok(candidates)
    }

    fn evaluate_off_grid(
        &mut self,
        candidates: &mut std::vec::IntoIter<Vec<(usize, BigUint)>>,
        evaluation_limit: usize,
    ) -> Result<()> {
        self.evaluate_integer_candidates(candidates, evaluation_limit, None)
    }

    fn evaluate_integer_candidates(
        &mut self,
        candidates: &mut std::vec::IntoIter<Vec<(usize, BigUint)>>,
        evaluation_limit: usize,
        mut grid_replays: Option<&mut GridReplays>,
    ) -> Result<()> {
        while self.evaluations < evaluation_limit {
            let Some(proposal) = candidates.as_slice().first() else {
                break;
            };
            self.check_time()?;
            if proposal.len() > 1 && self.has_funded_trident(proposal.iter().map(|(index, _)| *index)) {
                candidates.next();
                continue;
            }
            let grid_plan = grid_replays.as_ref().and_then(|_| {
                let mut plan = capacity_grid_plan(self.input, self.limits.parts, proposal)?;
                grid_widths(&mut plan);
                Some(plan)
            });
            if grid_plan.as_ref().is_some_and(|plan| {
                grid_replays.as_ref().is_some_and(|completed| completed.contains(plan))
            }) {
                candidates.next();
                continue;
            }
            let routes = proposal
                .iter()
                .map(|(index, input)| {
                    Ok(AllocatedRoute {
                        path: self.paths[*index].clone(),
                        amount_in: Amount::checked(input.clone())?,
                        amount_out: Amount::zero(),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            self.evaluations += 1;
            if grid_plan.is_none() {
                self.off_grid_evaluations += 1;
            }
            if let Some(allocation) = self.quote_routes(routes.iter().map(super::input_leg), true)? {
                self.offer_candidate(&allocation)?;
            }
            if let Some((completed, plan)) = grid_replays.as_deref_mut().zip(grid_plan) {
                completed.insert(&plan);
            }
            candidates.next();
        }
        Ok(())
    }

    fn single_route_order(&self, limit: usize) -> Vec<usize> {
        let mut order = (0..self.paths.len()).collect::<Vec<_>>();
        if self.execution.refinement_until.is_none()
            && limit == self.paths.len()
            && self.limits.max_evaluations >= self.paths.len()
            && self.scorer.as_ref().and_then(|s| s.max_plans()).is_none_or(|n| n >= limit)
        {
            return order;
        }
        order.sort_by(|&left, &right| {
            let left_index = left;
            let right_index = right;
            let left = &self.paths[left_index];
            let right = &self.paths[right_index];
            (right.amount_in == *self.input)
                .cmp(&(left.amount_in == *self.input))
                .then_with(|| {
                    (left_index < self.primary_count)
                        .cmp(&(right_index < self.primary_count))
                        .reverse()
                })
                .then_with(|| left.amount_in.0.is_zero().cmp(&right.amount_in.0.is_zero()))
                .then_with(|| {
                    xone_routing::compare_output_rates(
                        (&left.amount_out, &left.amount_in),
                        (&right.amount_out, &right.amount_in),
                    )
                })
                .then_with(|| right.amount_out.cmp(&left.amount_out))
        });
        order
    }

    fn local_off_grid_center(
        &self,
        finished: &BTreeSet<Vec<usize>>,
    ) -> Result<Option<Vec<(usize, BigUint)>>> {
        let leaders = self
            .scorer
            .iter()
            .flat_map(|scorer| scorer.priced_splits())
            .chain(self.best_splits.iter())
            .chain(self.shared_splits.iter().filter(|_| {
                self.best.is_none() || self.scorer.as_ref().is_some_and(|scorer| scorer.had_interruption())
            }));
        for best in leaders {
            self.check_time()?;
            let plan = best.routes.iter().map(|route| {
                let index = self.paths.iter().position(|path| path.edges == route.path.edges)
                    .ok_or_else(|| err("EXACT_IN_REFINEMENT_PATH_MISSING"))?;
                Ok((index, route.amount_in.0.clone()))
            }).collect::<Result<Vec<_>>>()?;
            if !finished.contains(&split_topology(&plan)) {
                return Ok(Some(plan));
            }
        }
        Ok(None)
    }

    /// The subset and cumulative input boundary retain execution order and rounding.
    fn independent_grid(
        &mut self,
        splits: usize,
        indices: &[usize],
        evaluation_end: usize,
        completed: &mut GridReplays,
    ) -> Result<bool> {
        #[derive(Clone)]
        struct Prefix {
            gross: BigUint,
            key: u128,
            previous: Option<(usize, usize, usize, usize)>,
        }
        struct Completion {
            net: BigInt,
            mask: usize,
            prefix: Prefix,
        }
        #[derive(Clone, Default)]
        struct Cell {
            prefixes: Vec<Prefix>,
            pruned: bool,
        }
        let Some(snapshot) = self.prepared else {
            return self.prepared_error.clone().map_or(Ok(false), Err);
        };
        let width = self.limits.parts + 1;
        let solana = self
            .pools
            .first()
            .is_some_and(|pool| pool.chain_key.starts_with("solana:"));
        let amount_bits = if solana { 64 } else { 256 };
        let boundaries: Vec<_> = (0..width)
            .map(|part| &self.input.0 * part / self.limits.parts)
            .collect();
        let count = 1usize << indices.len();
        let splits = splits.min(indices.len());
        let mut cells = vec![Cell::default(); count * width];
        cells[0].prefixes.push(Prefix {
            gross: BigUint::zero(),
            key: 0,
            previous: None,
        });
        let mut quotes = BTreeMap::<(usize, BigUint), Option<BigUint>>::new();
        let mut scopes = BTreeMap::<
            usize,
            (BTreeMap<String, Pool>, BTreeMap<String, String>),
        >::new();
        let admission = self.scorer.is_some();
        let replay_limit = independent_grid_replay_limit(
            evaluation_end.saturating_sub(self.evaluations),
            admission,
        );
        let mut completions = Vec::<Completion>::with_capacity(replay_limit);
        let mut needs_ordered_replay = false;
        let mut grid_evaluation_limit = false;
        let mut probe_traversal_stopped = false;
        let has_proposal = self.has_proposal();
        let (refinement, grid_traversal_exhausted) = super::with_grid_traversal_budget(|| {
            // A new shard always increases the mask, so the predecessor
            // variants are stable by the time a transition refers to them.
            for mask in 0..count {
                let used_routes = mask.count_ones() as usize;
                if used_routes >= splits {
                    continue;
                }
                for used in 0..self.limits.parts {
                    let current = cells[mask * width + used].clone();
                    if current.prefixes.is_empty() {
                        continue;
                    }
                    self.execution
                        .check(has_proposal || (self.scorer.is_none() && !completions.is_empty()))?;
                    for (bit, &index) in indices.iter().enumerate() {
                        if mask & (1 << bit) != 0 {
                            continue;
                        }
                        let first_end = if used_routes + 1 == splits {
                            self.limits.parts
                        } else {
                            used + 1
                        };
                        for end in first_end..=self.limits.parts {
                            if mask == 0 && end == self.limits.parts {
                                continue; // Single routes use the separate seed budget.
                            }
                            let input = &boundaries[end] - &boundaries[used];
                            if input.is_zero() {
                                continue;
                            }
                            let key = (index, input.clone());
                            if !quotes.contains_key(&key) {
                                if probe_traversal_stopped {
                                    // Use cached quotes for the rest of this pass.
                                    // Preserve new evaluations for ordered replay.
                                    continue;
                                }
                                self.execution
                                    .check(has_proposal || (self.scorer.is_none() && !completions.is_empty()))?;
                                let reserved_replays = if completions.is_empty() { 1 } else { replay_limit };
                                if self.evaluations.saturating_add(reserved_replays) >= evaluation_end {
                                    grid_evaluation_limit = true;
                                    // Cached shard prices can still form a complete split.
                                    continue;
                                }
                                self.evaluations += 1;
                                let amount = Amount::checked(input)?;
                                let (scoped, blocked) = scopes.entry(index).or_insert_with(|| {
                                    let scoped = snapshot.scope_for_paths(std::iter::once(
                                        self.paths[index].edges.as_slice(),
                                    ));
                                    let blocked = snapshot.blocked_for_scope(&scoped);
                                    (scoped, blocked)
                                });
                                let scoped = scoped.clone();
                                let quote = match snapshot
                                    .replay_owned_with_blocked(
                                        scoped,
                                        blocked,
                                        &self.paths[index].edges,
                                        &amount,
                                        self.execution.runtime.funds,
                                        None,
                                    )
                                    .map(|(quote, _)| quote)
                                {
                                    Ok(output) => (output.0.bits() <= amount_bits).then_some(output.0),
                                    Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                                        probe_traversal_stopped = true;
                                        continue;
                                    }
                                    Err(error) if error.0 == "BUDGET_EXHAUSTED" => return Err(error),
                                    Err(_) => None,
                                };
                                quotes.insert(key.clone(), quote);
                            }
                            let Some(output) = quotes.get(&key).and_then(|q| q.as_ref()) else {
                                continue;
                            };
                            let next_mask = mask | (1 << bit);
                            let position = next_mask * width + end;
                            let cell = &mut cells[position];
                            if current.pruned {
                                // Every prefix in this mask uses the same number
                                // of routes, so its fixed cost is identical. Gross
                                // dominance therefore also dominates the signed
                                // net objective, including when every net is negative.
                                // If the largest fits, all discarded prefixes
                                // fit and remain dominated for this extension.
                                // If it overflows, a discarded value could win.
                                if admission || (&current.prefixes[0].gross + output).bits() > amount_bits {
                                    needs_ordered_replay = true;
                                } else {
                                    cell.pruned = true;
                                }
                            }
                            for (variant, prefix) in current.prefixes.iter().enumerate() {
                                let gross = &prefix.gross + output;
                                if gross.bits() > amount_bits {
                                    continue;
                                }
                                let key = GridReplays::extend_key(prefix.key, index, end - used);
                                let previous = Some((mask, used, variant, index));
                                if end == self.limits.parts {
                                    if completed.contains_key(key) {
                                        // A prior admission rejection can leave numerically
                                        // dominated plans worth trying in ordered search.
                                        needs_ordered_replay |= admission;
                                        continue;
                                    }
                                    let cost = &self.cost.0 * next_mask.count_ones();
                                    let net = BigInt::from(gross.clone())
                                        - BigInt::from(cost);
                                    retain_grid_completion(
                                        &mut completions,
                                        Completion { net, mask: next_mask, prefix: Prefix { gross, key, previous } },
                                        replay_limit,
                                        |left, right| {
                                            (&right.net, &right.prefix.gross)
                                                .cmp(&(&left.net, &left.prefix.gross))
                                                .then_with(|| left.mask.count_ones().cmp(&right.mask.count_ones()))
                                        },
                                    );
                                    if replay_limit == 1 {
                                        break;
                                    }
                                    continue;
                                }
                                let Err(slot) = cell
                                    .prefixes
                                    .binary_search_by(|old| {
                                        gross.cmp(&old.gross).then_with(|| {
                                            if admission { old.key.cmp(&key) } else { std::cmp::Ordering::Equal }
                                        })
                                    })
                                else {
                                    continue;
                                };
                                if slot < EXACT_IN_GRID_PREFIXES_PER_CELL {
                                    cell.prefixes.insert(slot, Prefix { gross, key, previous });
                                } else {
                                    cell.pruned = true;
                                }
                                if cell.prefixes.len() > EXACT_IN_GRID_PREFIXES_PER_CELL {
                                    cell.prefixes.pop();
                                    cell.pruned = true;
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        });
        let refinement_cutoff = self.execution.finish(refinement)?;
        for (attempt, completion) in completions.into_iter().enumerate() {
            if self.evaluations >= evaluation_end {
                break;
            }
            if attempt != 0 {
                self.execution.check(has_proposal)?;
            }
            let mut used = self.limits.parts;
            let mut prefix = &completion.prefix;
            let mut proposal = Vec::new();
            while let Some((previous_mask, previous_used, previous_variant, path)) = prefix.previous {
                proposal.push((path, used - previous_used));
                used = previous_used;
                prefix = &cells[previous_mask * width + used].prefixes[previous_variant];
            }
            proposal.reverse();
            let replay = self.replay_grid_plan(&proposal)?;
            let Some((allocation, true)) = replay.filter(|(allocation, _)| {
                allocation.gross_buy_amount.0 == completion.prefix.gross && allocation.sell_amount == *self.input
            }) else {
                xone_protocol_math::work_budget::check_traversal_budget()?;
                return Err(err("EXACT_IN_GRID_REPLAY_MISMATCH"));
            };
            completed.insert(&proposal);
            if self.offer_candidate(&allocation)? {
                break;
            }
            needs_ordered_replay = true;
        }
        if refinement_cutoff {
            return Err(err(REFINEMENT_CUTOFF));
        }
        // An admission rejection leaves ordered search room to recover
        // executable combinations the grid did not retain.
        Ok(!needs_ordered_replay
            && !probe_traversal_stopped
            && !grid_traversal_exhausted
            && !grid_evaluation_limit)
    }

    fn enumerate(
        &mut self,
        proposals: &mut Vec<(usize, usize)>,
        remaining: usize,
        depth: usize,
        completed: &mut GridReplays,
    ) -> Result<()> {
        self.check_time()?;
        let widths = if depth == 1 {
            vec![remaining]
        } else {
            let target = remaining / depth;
            let mut widths = (1..=remaining - depth + 1).collect::<Vec<_>>();
            widths.sort_by_key(|width| width.abs_diff(target));
            widths
        };
        // Try each route at the balanced width before spending work on
        // variations of an earlier route that may have insufficient capacity.
        for width in widths {
            for index in 0..self.paths.len() {
                if self.exhausted {
                    return Ok(());
                }
                if !self.can_split[index] || proposals.iter().any(|&(p, _)| p == index) {
                    continue;
                }
                proposals.push((index, width));
                if depth > 1 {
                    self.enumerate(proposals, remaining - width, depth - 1, completed)?;
                } else if !completed.contains(proposals) {
                    let before = self.evaluations;
                    self.evaluate(proposals)?;
                    if self.evaluations != before {
                        completed.insert(proposals);
                    }
                }
                proposals.pop();
            }
        }
        Ok(())
    }

    fn seed_shared_pair_orders(
        &mut self,
        completed: &mut GridReplays,
        seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
    ) -> Result<()> {
        let evaluation_end = self.evaluations + (self.limits.max_evaluations - self.evaluations) / 4;
        let pairs = shared_pool_pairs(
            self.pools,
            self.paths.iter().map(|path| path.edges.as_slice()),
            evaluation_end - self.evaluations,
            |left, right| self.can_split[left] && self.can_split[right],
            || self.check_time(),
        )?;
        let refine = self.execution.refinement_until.is_some();
        for plan in balanced_shared_pair_plans(&pairs, self.input, self.limits.parts, refine) {
            if self.evaluations >= evaluation_end {
                break;
            }
            self.check_time()?;
            if seen.insert(plan.clone()) {
                xone_protocol_math::work_budget::check_traversal_budget()?;
                self.evaluate_integer_candidates(
                    &mut vec![plan].into_iter(),
                    evaluation_end,
                    Some(completed),
                )?;
                xone_protocol_math::work_budget::check_traversal_budget()?;
            }
        }
        Ok(())
    }

    fn seed_large_splits(
        &mut self,
        max_splits: usize,
        completed: &mut GridReplays,
    ) -> Result<()> {
        let ceiling = self.evaluations + (self.limits.max_evaluations - self.evaluations) / 3;
        let mut scored_prefixes = BTreeMap::new();
        for splits in 3..=max_splits {
            let remaining_budget = ceiling.saturating_sub(self.evaluations);
            if remaining_budget == 0 || (remaining_budget < splits && scored_prefixes.is_empty()) {
                break;
            }
            let quota = (remaining_budget / (max_splits - splits + 1))
                .max(splits)
                .min(remaining_budget);
            let end = self.evaluations + quota;
            let mut beam: Vec<(Vec<(usize, usize)>, BigInt)> = vec![(vec![], BigInt::zero())];
            for depth in 0..splits {
                let used = self.limits.parts * depth / splits;
                let units = self.limits.parts * (depth + 1) / splits - used;
                let mut next = Vec::new();
                // Reserve work for all remaining depths, including complete
                // allocations; a broad first layer must not starve the last.
                let layer_end =
                    self.evaluations + end.saturating_sub(self.evaluations) / (splits - depth);
                for (prefix, _) in &beam {
                    self.check_time()?;
                    xone_protocol_math::work_budget::check_traversal_budget()?;
                    for index in 0..self.paths.len() {
                        if self.exhausted {
                            break;
                        }
                        if !self.can_split[index] || prefix.iter().any(|&(p, _)| p == index) {
                            continue;
                        }
                        let mut proposal = prefix.clone();
                        proposal.push((index, units));
                        if depth + 1 == splits {
                            if self.evaluations < layer_end && !completed.contains(&proposal) {
                                self.evaluate(&proposal)?;
                                xone_protocol_math::work_budget::check_traversal_budget()?;
                                completed.insert(&proposal);
                            }
                        } else {
                            let score = match scored_prefixes.entry(proposal.clone()) {
                                Entry::Occupied(entry) => entry.into_mut(),
                                Entry::Vacant(_) if self.evaluations >= layer_end => continue,
                                Entry::Vacant(entry) => {
                                    let allocation = self.evaluate(&proposal)?;
                                    xone_protocol_math::work_budget::check_traversal_budget()?;
                                    entry.insert(allocation.map(|allocation| {
                                        allocation.signed_net_buy_amount(self.cost)
                                    }))
                                }
                            };
                            if let Some(net) = score {
                                next.push((proposal, net.clone()));
                            }
                        }
                    }
                    if self.exhausted {
                        break;
                    }
                }
                next.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                next.truncate(8);
                beam = next;
                if beam.is_empty() {
                    break;
                }
            }
        }
        Ok(())
    }
}

/// Counts complete grid proposals with saturation at the caller's work limit.
pub(super) fn proposal_count(
    paths: usize,
    first_only: usize,
    parts: usize,
    splits: usize,
    cap: usize,
) -> usize {
    let ordinary = paths - first_only;
    let mut total = 0u128;
    let mut suffix_permutations = 1u128;
    let mut compositions = 1u128;
    for k in 1..=splits.min(paths).min(parts).min(ordinary + 1) {
        if k > 1 {
            suffix_permutations =
                suffix_permutations.saturating_mul((ordinary - (k - 2)) as u128);
            compositions = compositions.saturating_mul((parts - k + 1) as u128) / (k - 1) as u128;
        }
        let permutations = suffix_permutations.saturating_mul((paths - (k - 1)) as u128);
        total = total.saturating_add(permutations.saturating_mul(compositions));
        if total > cap as u128 {
            return cap.saturating_add(1);
        }
    }
    total as usize
}

pub fn optimize_with_limits<'a>(
    pools: &'a [Pool],
    paths: &'a (impl xone_routing::CandidatePaths<PathQuote> + ?Sized),
    input: &'a Amount,
    cost: &'a Amount,
    limits: OptimizationLimits,
    execution: OptimizationExecution<'a>,
) -> Result<OptimizationResult> {
    optimize_inner(
        pools,
        paths.into(),
        input,
        cost,
        limits,
        AllocationExecution {
            runtime: execution,
            refinement_until: None,
        },
        None,
    )
}

/// Stop refining at the optional-work cutoff once a complete allocation exists.
/// The request's deadline and cancellation still apply to the returned value.
pub fn optimize_with_refinement_cutoff<'a>(
    pools: &'a [Pool],
    candidates: impl Into<ExactInCandidates<'a>>,
    input: &'a Amount,
    cost: &'a Amount,
    limits: OptimizationLimits,
    execution: OptimizationExecution<'a>,
    refine_until: Instant,
) -> Result<OptimizationResult> {
    optimize_inner(
        pools,
        candidates.into(),
        input,
        cost,
        limits,
        AllocationExecution {
            runtime: execution,
            refinement_until: Some(refine_until),
        },
        None,
    )
}

/// Score every complete allocation in the evaluated ordered grid. The service
/// must supply costs in buy-token atoms and honor the same cancellation/deadline.
/// An incomplete price/cost for any candidate selects the raw best of this same
/// evaluated set. No additive DP shortcut is valid for arbitrary plan costs.
pub fn optimize_with_costs(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<PathQuote> + ?Sized),
    input: &Amount,
    limits: OptimizationLimits,
    execution: OptimizationExecution<'_>,
    evaluator: &mut dyn FnMut(&Allocation) -> Result<Option<Amount>>,
) -> Result<CostOptimization<OptimizationResult>> {
    optimize_costed(
        pools,
        paths.into(),
        input,
        limits,
        AllocationExecution {
            runtime: execution,
            refinement_until: None,
        },
        CandidateChecks {
            priced_seed: None,
            evaluate: &mut |allocation| evaluator(allocation).map(CandidateCost::from),
            max_plans: None,
        },
    )
}

pub fn optimize_with_costs_and_refinement(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<PathQuote> + ?Sized),
    input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    evaluator: &mut dyn FnMut(&Allocation) -> Result<Option<Amount>>,
) -> Result<CostOptimization<OptimizationResult>> {
    optimize_with_candidate_checks(pools, paths, input, limits, refinement, &mut |allocation| {
        evaluator(allocation).map(CandidateCost::from)
    })
}

pub fn optimize_with_candidate_checks(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<PathQuote> + ?Sized),
    input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    evaluator: &mut CostEvaluator<'_, Allocation>,
) -> Result<CostOptimization<OptimizationResult>> {
    optimize_with_budgeted_candidate_checks(
        pools,
        paths,
        input,
        limits,
        refinement,
        CandidateChecks {
            priced_seed: None,
            evaluate: evaluator,
            max_plans: None,
        },
    )
}

pub fn optimize_with_budgeted_candidate_checks<'a>(
    pools: &'a [Pool],
    candidates: impl Into<ExactInCandidates<'a>>,
    input: &'a Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'a>,
    checks: CandidateChecks<'_, Allocation>,
) -> Result<CostOptimization<OptimizationResult>> {
    optimize_costed(
        pools,
        candidates.into(),
        input,
        limits,
        AllocationExecution {
            runtime: refinement.execution,
            refinement_until: Some(refinement.refine_until),
        },
        checks,
    )
}

/// Rank only complete allocations that pass the caller's plan admission.
pub fn optimize_with_admission<'a>(
    pools: &'a [Pool],
    candidates: impl Into<ExactInCandidates<'a>>,
    input: &'a Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'a>,
    admit: &mut AdmissionEvaluator<'_, Allocation>,
) -> Result<OptimizationResult> {
    let mut scorer = Scorer::admission(admit);
    optimize_inner(
        pools,
        candidates.into(),
        input,
        &Amount::zero(),
        limits,
        AllocationExecution {
            runtime: refinement.execution,
            refinement_until: Some(refinement.refine_until),
        },
        Some(&mut scorer),
    )
}

fn optimize_costed<'a>(
    pools: &'a [Pool],
    candidates: ExactInCandidates<'a>,
    input: &'a Amount,
    limits: OptimizationLimits,
    execution: AllocationExecution<'a>,
    checks: CandidateChecks<'_, Allocation>,
) -> Result<CostOptimization<OptimizationResult>> {
    let mut scorer = Scorer::new(checks);
    let mut optimized = optimize_inner(
        pools,
        candidates,
        input,
        &Amount::zero(),
        limits,
        execution,
        Some(&mut scorer),
    )?;
    let (allocation, ranking) =
        scorer.finish(optimized.allocation, optimized.off_grid_evaluations > 0);
    optimized.selected_outside_grid = optimized.off_grid_evaluations > 0
        && !on_grid(
            input,
            limits.distinct_parts(input),
            allocation.routes.iter().map(|route| &route.amount_in.0),
        );
    optimized.allocation = allocation;
    Ok(CostOptimization {
        optimization: optimized,
        ranking,
    })
}

fn optimize_inner<'a>(
    pools: &'a [Pool],
    candidates: ExactInCandidates<'a>,
    input: &'a Amount,
    cost: &'a Amount,
    limits: OptimizationLimits,
    execution: AllocationExecution<'a>,
    scorer: Option<&mut Scorer<'_, Allocation>>,
) -> Result<OptimizationResult> {
    let ExactInCandidates { paths, primary_count, split_seed, deferred } = candidates;
    if paths.is_empty() {
        return Err(err("NO_ROUTE"));
    }
    if pools
        .first()
        .is_some_and(|p| p.chain_key.starts_with("solana:"))
        && input.0.bits() > 64
    {
        return Err(err("EXACT_IN_SOLANA_AMOUNT_WIDTH"));
    }
    if !(1..=100).contains(&limits.parts)
        || !(1..=MAX_SPLITS).contains(&limits.max_splits)
        || limits.max_evaluations == 0
        || limits.max_evaluations > 1_000_000
        || primary_count > 256
        || input.0.is_zero()
        || input.0.bits() > 256
    {
        return Err(err("INVALID_OPTIMIZER_BUDGET"));
    }
    execution.check_deadline()?;
    let mut unique = BTreeSet::new();
    if paths
        .iter()
        .any(|path| !unique.insert(path.edges.as_slice()))
    {
        return Err(err("EXACT_IN_DUPLICATE_CANDIDATE"));
    }
    super::validate_candidate_pair(
        pools,
        paths.iter().map(|path| (path.edges.as_slice(), path.tokens.as_slice())),
    )?;
    let limits = OptimizationLimits {
        parts: limits.distinct_parts(input),
        ..limits
    };
    let prepared_bank = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect::<BTreeMap<_, _>>();
    let (prepared, prepared_error) = match xone_routing::PreparedExactInSnapshot::from_owned(
        prepared_bank,
        execution.runtime.funds,
    ) {
        Ok(snapshot) => (Some(snapshot), None),
        Err(error) => (None, Some(error)),
    };
    let can_split: Vec<_> = paths.iter().map(|path| {
        execution.runtime.funds.is_none()
            || !path.edges.iter().any(|edge| edge.protocol == xone_domain::trident::PROFILE)
    }).collect();
    let split_paths = can_split.iter().filter(|&&eligible| eligible).count();
    let mut solver = Solver {
        pools,
        paths,
        primary_count,
        can_split,
        input,
        cost,
        limits,
        execution,
        prepared: prepared.as_ref(),
        prepared_error,
        evaluations: 0,
        off_grid_evaluations: 0,
        best: None,
        best_splits: SplitLeaders::new(),
        shared_splits: SplitLeaders::new(),
        exhausted: false,
        scorer,
    };
    let splits = limits.off_grid_split_limit(input, split_paths).max(1);
    let grid_splits = splits.min(limits.parts);
    let count = proposal_count(
        split_paths,
        0,
        limits.parts,
        grid_splits,
        limits.max_evaluations,
    ) + (paths.len() - split_paths);
    let full_probes = paths.iter().filter(|path| path.amount_in == *input).count();
    let mut seen = BTreeSet::new();
    let retained_seed = (split_seed.len() >= 2
        && split_seed.len() <= splits
        && split_seed.iter().all(|(path, amount)| {
            solver.can_split.get(*path) == Some(&true) && !amount.0.is_zero() && seen.insert(*path)
        })
        && split_seed.iter().map(|(_, amount)| &amount.0).sum::<BigUint>() == input.0)
        .then(|| split_seed.iter().map(|(path, amount)| (*path, amount.0.clone())).collect::<Vec<_>>());
    let seed_limit = limits.single_route_seed_limit(paths.len(), splits, full_probes);
    let seed_limit = solver.scorer.as_ref().map_or(seed_limit, |scorer| {
        scorer.single_route_seed_limit(seed_limit, splits)
    });
    let seed_limit = if retained_seed.is_some() && full_probes == 0 {
        0
    } else {
        seed_limit
    };
    let mut seed_limited = seed_limit < paths.len();
    let mut single_routes = solver.single_route_order(seed_limit);
    if let Some(scorer) = &solver.scorer {
        scorer.prioritize_full_seeds(
            &mut single_routes[..full_probes],
            seed_limit.min(limits.max_evaluations),
            |&index| paths[index].edges.len() == 1,
            |&index, seed| index == seed,
        );
    }
    let mut single_routes = single_routes.into_iter();
    let seeded = (|| {
        for path in single_routes.by_ref().take(seed_limit) {
            solver.evaluate(&[(path, limits.parts)])?;
            if solver.exhausted {
                break;
            }
        }
        Ok(())
    })();
    let mut single_route_baseline = solver.best.clone();
    let mut single_route_evaluations = solver.evaluations;
    let mut used_independent_grid = false;
    let mut independent_grid_evaluations = 0;
    let mut grid_exhaustive = false;
    let mut attained_amount_bound = None;
    let mut off_grid = Vec::new().into_iter();
    let mut postponed = Vec::new();
    let mut off_grid_seeds = BTreeSet::new();
    let mut completed = GridReplays::default();
    let mut seed_truncated = false;
    let initial_step = (&input.0 / limits.parts / 2u8).max(BigUint::one());
    let refinement = seeded.and_then(|()| {
        if splits == 1 || solver.exhausted {
            grid_exhaustive = !seed_limited && !solver.exhausted;
            return Ok(());
        }
        let improvement_limit = solver.evaluations
            + (limits.max_evaluations - solver.evaluations).div_ceil(3);
        // The retained allocation has known quantities. Let it compete before
        // the grid reserves the remaining evaluations for its own proposals.
        let mut capacity = CapacityReplays::default();
        let mut try_capacity = |solver: &mut Solver<'_, '_, '_>, seed, retained: bool| {
            let improving = !retained && solver.best.is_some();
            let end = if improving { improvement_limit } else { limits.max_evaluations };
            let off_grid_limit = limits.max_evaluations.checked_sub(count);
            let grid_only = (improving && off_grid_limit.is_some_and(|n| solver.off_grid_evaluations >= n))
                .then_some((input, limits.parts));
            capacity.try_seed(seed, &mut off_grid_seeds, &[], grid_only, |plan| {
                let before = solver.scorer.as_deref().map_or(0, Scorer::rejection_count);
                let off_grid_before = solver.off_grid_evaluations;
                solver.evaluate_integer_candidates(
                    &mut vec![plan].into_iter(),
                    end,
                    Some(&mut completed),
                )?;
                // A rejected off-grid replay may have used the last spare
                // slot. Its equal-quantity reverse is also off-grid.
                Ok(solver.evaluations < end
                    && (solver.off_grid_evaluations == off_grid_before
                        || off_grid_limit.is_none_or(|n| solver.off_grid_evaluations < n))
                    && solver.scorer.as_deref().is_some_and(|s| s.rejection_count() > before))
            })
        };
        if let Some(seed) = retained_seed {
            try_capacity(&mut solver, seed, true)?;
        }
        if solver.evaluations < limits.max_evaluations
            && (seed_limited || solver.execution.refinement_until.is_some())
            && paths.iter().any(|path| &path.amount_in < input)
        {
            // A path with limited capacity may still improve the output of
            // a full order when used for only part of the input.
            let can_split = solver.can_split.clone();
            let probes = paths.iter().enumerate().filter_map(|(index, path)| {
                can_split[index].then_some((index, &path.amount_in, &path.amount_in, path.edges.as_slice()))
            });
            let mut efficient_probes = probes.clone().collect::<Vec<_>>();
            efficient_probes.sort_by(|(left, _, _, _), (right, _, _, _)| {
                let left = &paths[*left];
                let right = &paths[*right];
                xone_routing::compare_output_rates(
                    (&left.amount_out, &left.amount_in),
                    (&right.amount_out, &right.amount_in),
                )
                .then_with(|| right.amount_in.cmp(&left.amount_in))
            });
            let by_id = pools.iter().map(|pool| (pool.pool_id.as_str(), pool)).collect();
            let execution = solver.execution;
            // Capacity probes are part of the request budget. The optional
            // refinement cutoff is handled by the solver and must not turn a
            // cancellation or hard deadline into a refinement result here.
            let check = move || execution.check_deadline();
            let mut seeds = capacity_seed_results(
                &by_id, input, splits, None, false, &[], efficient_probes.iter().copied(), check,
            )
            .chain(capacity_seed_results(&by_id, input, splits, None, false, &[], probes, check));
            while solver.evaluations < limits.max_evaluations
                && (solver.best.is_none() || solver.evaluations < improvement_limit)
            {
                let seed = match seeds.next() {
                    Some(Ok(CapacitySeed::Plan(seed))) => seed,
                    Some(Ok(CapacitySeed::Truncated)) => {
                        seed_truncated = true;
                        continue;
                    }
                    Some(Err(error)) => return Err(error),
                    None => break,
                };
                try_capacity(&mut solver, seed, false)?;
            }
        }
        if solver.evaluations == limits.max_evaluations {
            // The seed phase can spend the last evaluation before the
            // allocator attempts a grid proposal and records exhaustion.
            grid_exhaustive = !seed_limited
                && solver.evaluations - solver.off_grid_evaluations >= count;
            solver.exhausted |= !grid_exhaustive;
            return Ok(());
        }
        // All single routes already competed. For a large gross-only grid,
        // a matching off-grid bound also proves no enumerated split can win.
        let can_prove = deferred.is_empty() && !seed_limited
            && solver.execution.refinement_until.is_some()
            && solver.scorer.as_ref().is_none_or(|scorer| !scorer.ranks_costs())
            && solver.cost.0.is_zero()
            && count > limits.max_evaluations;
        if can_prove {
            attained_amount_bound = solver.attained_bound()?;
            if attained_amount_bound.is_some() {
                return Ok(());
            }
        }
        let fee_seed_overhead = solver.seed_fee_topologies(count, grid_splits, &mut completed)?;
        if solver.execution.refinement_until.is_some() {
            let off_grid_limit = if seed_limited || count > limits.max_evaluations {
                // Preserve evaluations for grid candidates when exhaustive
                // search is unaffordable. Unused evaluations can return
                // to the remaining off-grid candidates after the grid pass.
                solver.evaluations + (limits.max_evaluations - solver.evaluations) / 2
            } else {
                // Leave room for every unvisited grid plan when the grid fits.
                let grid_evaluations =
                    solver.evaluations - solver.off_grid_evaluations - fee_seed_overhead;
                limits.max_evaluations - count.saturating_sub(grid_evaluations)
            };
            let mut proposals = solver.off_grid_candidates(splits)?;
            proposals.retain(|proposal| !off_grid_seeds.contains(proposal));
            off_grid_seeds.extend(proposals.iter().cloned());
            off_grid = proposals.into_iter();
            solver.evaluate_off_grid(&mut off_grid, off_grid_limit)?;
            if can_prove
                && solver.best.as_ref().is_some_and(|best| {
                    single_route_baseline
                        .as_ref()
                        .is_none_or(|baseline| best.gross_buy_amount > baseline.gross_buy_amount)
                })
            {
                attained_amount_bound = solver.attained_bound()?;
                if attained_amount_bound.is_some() {
                    return Ok(());
                }
            }
        }
        let remaining = limits.max_evaluations - solver.evaluations;
        let admission = solver.scorer.as_ref().is_some_and(|scorer| !scorer.ranks_costs());
        let minimum_grid_work = if admission {
            MIN_INDEPENDENT_GRID_EVALUATIONS * GRID_ADMISSION_EVALUATION_DIVISOR
        } else {
            MIN_INDEPENDENT_GRID_EVALUATIONS
        };
        if grid_splits >= 2 && remaining >= minimum_grid_work
            && solver.scorer.as_ref().is_none_or(|scorer| !scorer.ranks_costs())
            && limits.parts <= MAX_INDEPENDENT_GRID_PARTS
        {
            let allow_partial = count > limits.max_evaluations
                && remaining / 3 >= MIN_INDEPENDENT_GRID_EVALUATIONS;
            let eligible = paths.iter().enumerate().filter_map(|(index, path)| {
                solver.can_split[index].then_some((index, path.edges.as_slice()))
            });
            if let Some((indices, complete)) = independent_grid_scope(pools, eligible, allow_partial, || solver.check_time())? {
                let before = solver.evaluations;
                let evaluation_end = independent_grid_evaluation_end(before, remaining, complete, admission);
                let grid = solver.independent_grid(grid_splits, &indices, evaluation_end, &mut completed);
                independent_grid_evaluations = solver.evaluations - before;
                used_independent_grid = grid? && complete;
            }
        }
        if !used_independent_grid && !solver.exhausted {
            if count > limits.max_evaluations && grid_splits >= 2 {
                super::with_split_traversal_budget(2, || {
                    solver.seed_shared_pair_orders(&mut completed, &mut off_grid_seeds)?;
                    solver.seed_large_splits(grid_splits, &mut completed)
                })?;
                let quota = (limits.max_evaluations - solver.evaluations)
                    / EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR;
                if quota > 0 && solver.execution.refinement_until.is_some() {
                    if let Some(center) = solver.local_off_grid_center(&BTreeSet::new())? {
                        // A broad ordered grid can consume all remaining work.
                        // Let an already replayed split compete at nearby integer amounts first.
                        let mut neighbors = early_split_neighbors(
                            input,
                            limits.parts,
                            &center,
                            &initial_step,
                            &mut off_grid_seeds,
                        )
                        .into_iter();
                        let end = solver.evaluations + quota;
                        let early = super::with_split_traversal_budget(
                            EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR as u64,
                            || solver.evaluate_off_grid(&mut neighbors, end),
                        );
                        postponed.extend(neighbors);
                        early?;
                    }
                }
            }
            for k in 2..=grid_splits {
                solver.enumerate(&mut Vec::new(), limits.parts, k, &mut completed)?;
                if solver.exhausted {
                    break;
                }
            }
        }
        let split_grid_exhaustive = !solver.exhausted;
        for path in single_routes {
            if solver.evaluations == limits.max_evaluations {
                break;
            }
            let before = solver.evaluations;
            let result = solver.evaluate(&[(path, limits.parts)]);
            single_route_evaluations += solver.evaluations - before;
            if let Some(candidate) = result? {
                if single_route_baseline
                    .as_ref()
                    .is_none_or(|best| {
                        Solver::compare_allocations(&candidate, best, cost).is_gt()
                    })
                {
                    single_route_baseline = Some(candidate);
                }
            }
        }
        seed_limited = single_route_evaluations < paths.len();
        grid_exhaustive = split_grid_exhaustive && !seed_limited;
        // The grid's probe allowance can end before the request's allowance.
        // Pending splits can still use any remaining evaluations and steps.
        solver.evaluate_off_grid(&mut off_grid, limits.max_evaluations)?;
        let mut step = initial_step.clone();
        let mut finished = BTreeSet::new();
        let mut paused = Vec::new();
        let neighbors = |solver: &Solver<'_, '_, '_>, center: &[(usize, BigUint)], step: &BigUint,
                         completed: &GridReplays, seen: &mut BTreeSet<_>| -> Result<_> {
            Ok(if step.is_zero() {
                let grid = SplitGrid {
                    total: input,
                    parts: limits.parts,
                    exhaustive: split_grid_exhaustive,
                    completed,
                    uses_widths: true,
                };
                let qualify = |_: &mut [(usize, BigUint)]| solver.check_time().map(|()| true);
                let uncovered = |plan: &mut [(usize, BigUint)]| {
                    solver.check_time()?;
                    Ok(!grid.covered(plan))
                };
                let mut neighbors = merge_split_route_neighbors(center, seen, uncovered)?;
                neighbors.extend(shared_split_order_neighbors(
                    &grid, center, pools, |index| &paths[index].edges,
                    seen, qualify,
                )?);
                let alternatives = || (0..paths.len()).filter(|&path| solver.can_split[path]);
                neighbors.extend(expand_split_route_neighbors(
                    center, splits, alternatives(), seen, uncovered,
                )?);
                neighbors.extend(split_route_replacements(
                    &grid, center, alternatives(), seen, qualify,
                )?);
                neighbors
            } else {
                integer_split_neighbors(input, limits.parts, center, step, seen)
            }.into_iter())
        };
        let mut evaluation_end = None;
        while solver.execution.refinement_until.is_some()
            && off_grid.len() == 0
            && finished.len() < MAX_SPLIT_REFINEMENT_STARTS
            && (!split_grid_exhaustive || input.0 > BigUint::from(limits.parts))
        {
            let Some(center) = solver.local_off_grid_center(&finished)? else {
                break;
            };
            let end = match evaluation_end {
                Some(end) => end,
                None => {
                    let mut alternatives = finished.clone();
                    alternatives.insert(split_topology(&center));
                    let end = split_refinement_evaluation_end(
                        solver.evaluations,
                        limits.max_evaluations,
                        solver.local_off_grid_center(&alternatives)?.is_some(),
                    );
                    evaluation_end = Some(end);
                    end
                }
            };
            let replacing = step.is_zero();
            off_grid = neighbors(&solver, &center, &step, &completed, &mut off_grid_seeds)?;
            if off_grid.len() == 0 {
                if replacing {
                    finished.insert(split_topology(&center));
                    step.clone_from(&initial_step);
                    evaluation_end = None;
                } else {
                    step >>= 1;
                }
                continue;
            }
            if solver.evaluations == limits.max_evaluations {
                break;
            }
            solver.evaluate_integer_candidates(
                &mut off_grid,
                end,
                replacing.then_some(&mut completed),
            )?;
            if solver.evaluations == end && end < limits.max_evaluations {
                // This is a handoff to another topology. Postponed neighbors
                // can still be evaluated within the request's remaining budget.
                postponed.extend(off_grid.by_ref());
                if grid_exhaustive {
                    if let Some(next) = solver.local_off_grid_center(&finished)? {
                        if split_topology(&next) == split_topology(&center) && (!replacing || next != center) {
                            paused.push((next, if replacing { initial_step.clone() } else { step.clone() }));
                        }
                    }
                }
                finished.insert(split_topology(&center));
                step.clone_from(&initial_step);
                evaluation_end = None;
                continue;
            }
            if replacing && off_grid.len() == 0 {
                if solver.local_off_grid_center(&finished)?.is_none_or(|next| next == center) {
                    finished.insert(split_topology(&center));
                    evaluation_end = None;
                }
                step.clone_from(&initial_step);
            }
        }
        if off_grid.len() == 0 && !postponed.is_empty() {
            off_grid = std::mem::take(&mut postponed).into_iter();
            solver.evaluate_integer_candidates(&mut off_grid, limits.max_evaluations, Some(&mut completed))?;
        }
        if grid_exhaustive && off_grid.len() == 0 && solver.execution.refinement_until.is_some() {
            let (plans, deferred) = remaining_shared_splits(
                pools, paths.iter().enumerate().filter_map(|(i, path)| solver.can_split[i].then_some((i, path.edges.as_slice()))),
                input, OptimizationLimits { max_evaluations: limits.max_evaluations - solver.evaluations, ..limits },
                Quantity::Input, &[], &off_grid_seeds, || solver.check_time(),
            )?;
            off_grid = plans.into_iter();
            if deferred.is_some() || !paused.is_empty() {
                off_grid_seeds.extend(off_grid.as_slice().iter().cloned());
            }
            solver.evaluate_off_grid(&mut off_grid, limits.max_evaluations)?;
            if let Some(triple) = deferred {
                triple.queue(&mut off_grid, limits.max_evaluations - solver.evaluations,
                    &mut off_grid_seeds, || solver.check_time())?;
                solver.evaluate_off_grid(&mut off_grid, limits.max_evaluations)?;
            }
        }
        // The next finer step or order change need not have been queued at
        // handoff. Check for an actual missed neighbor after all backfills.
        for (center, mut step) in paused {
            while off_grid.len() == 0 {
                solver.check_time()?;
                off_grid = neighbors(&solver, &center, &step, &completed, &mut off_grid_seeds)?;
                if step.is_zero() {
                    break;
                }
                step >>= 1;
            }
        }
        Ok(())
    });
    // Deferred topologies cannot enter the ordinary grid or the seed set.
    let refinement = refinement.and_then(|()| {
        if limits.max_splits < 2 { return Ok(()); }
        for (index, edges) in deferred {
            let first = &paths[*index];
            let tokens: Vec<_> = std::iter::once(first.tokens[0].clone())
                .chain(edges.iter().map(|e| e.to.clone())).collect();
            for part in 1..limits.parts {
                solver.check_time()?;
                if solver.evaluations >= limits.max_evaluations {
                    solver.exhausted = true;
                    grid_exhaustive = false;
                    return Ok(());
                }
                solver.evaluations += 1;
                let a = Amount(&input.0 * part / limits.parts);
                let b = Amount(&input.0 - &a.0);
                let legs: [super::InputLeg<'_>; 2] = [(&first.edges, &first.tokens, &a), (edges, &tokens, &b)];
                if let Some(allocation) = solver.quote_routes(legs.into_iter(), true)? {
                    solver.offer_candidate(&allocation)?;
                }
            }
        }
        Ok(())
    });
    // Pending proposals witness an allocation limit only on a normal return.
    // A deadline, traversal cutoff or failed price check can also leave them queued.
    let allocation_limit_hit = solver.exhausted
        || seed_truncated
        || (refinement.is_ok()
            && (seed_limited
                || ((off_grid.len() != 0 || !postponed.is_empty()) && attained_amount_bound.is_none())));
    let (refinement_deadline_hit, work_exhausted) = solver
        .execution
        .finish_allocation(refinement, solver.has_proposal())?;
    let candidate_checks_interrupted = solver.scorer.as_ref().is_some_and(|s| s.had_interruption());
    // An interrupted check leaves that candidate's eligibility unknown,
    // even if the enumeration reached every grid point.
    grid_exhaustive &= !candidate_checks_interrupted;
    solver.exhausted = allocation_limit_hit
        || refinement_deadline_hit
        || work_exhausted
        || candidate_checks_interrupted;
    let ordered_execution_available = solver.best.is_some();
    let shared_split_candidates = solver.shared_splits.into_entries();
    let allocation = solver.best.or_else(|| shared_split_candidates.first().cloned()).ok_or_else(|| {
        err(if solver.exhausted {
            "BUDGET_EXHAUSTED"
        } else if solver.scorer.as_ref().is_some_and(|s| s.execution_unverified()) {
            "INDEPENDENT_SIMULATION_UNAVAILABLE"
        } else if solver
            .scorer
            .as_ref()
            .is_some_and(|s| s.ranks_costs() && s.execution_rejected())
        {
            "SIMULATION_FAILED"
        } else {
            "NO_EXECUTABLE_ALLOCATION"
        })
    })?;
    if allocation.sell_amount != *input {
        return Err(err("INPUT_CONSERVATION"));
    }
    let off_grid_pending = if attained_amount_bound.is_none() {
        off_grid
            .as_slice()
            .iter()
            .chain(&postponed)
            .filter(|plan| !on_grid(input, limits.parts, plan.iter().map(|(_, amount)| amount)))
            .count()
    } else {
        0
    };
    let selected_outside_grid = solver.off_grid_evaluations > 0
        && !on_grid(
            input,
            limits.parts,
            allocation.routes.iter().map(|route| &route.amount_in.0),
        );
    Ok(OptimizationResult {
        allocation,
        ordered_execution_available,
        shared_split_candidates,
        single_route_baseline,
        single_route_evaluations,
        evaluations: solver.evaluations,
        budget_exhausted: solver.exhausted,
        allocation_limit_hit,
        refinement_deadline_hit,
        grid_exhaustive: grid_exhaustive
            && !work_exhausted
            && !solver.scorer.as_ref().is_some_and(|s| s.had_interruption()),
        used_independent_grid,
        independent_grid_evaluations,
        attained_amount_bound,
        off_grid_evaluations: solver.off_grid_evaluations,
        off_grid_pending,
        selected_outside_grid,
    })
}
