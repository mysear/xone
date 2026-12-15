use super::SearchStats;
use crate::reserve_curve_bound::{self, Curve, Quantity};
use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{Amount, Pool};
use xone_routing::{evaluate_path, exact_out, Edge, Funds};

pub const BRANCH_EVALUATIONS: usize = 256;
pub const LARGE_BRANCH_PARTS: usize = 32;
pub const MAX_BRANCH_TRIPLE_ATOMS: usize = crate::MAX_SHARED_PAIR_ATOMS;
pub const MAX_BRANCH_TRIPLE_HOPS: usize = 2;
pub const MAX_BRANCH_TRIPLE_ESTIMATES: usize =
    (MAX_BRANCH_TRIPLE_ATOMS - 1) * (MAX_BRANCH_TRIPLE_ATOMS - 2) / 2;
// The branches must fund the suffix input, which can exceed the user's output target.
pub const MAX_BRANCH_TRIPLE_OUTPUT_ATOMS: usize = 512;
pub const MAX_BRANCH_TRIPLE_OUTPUT_ESTIMATES: usize =
    (MAX_BRANCH_TRIPLE_OUTPUT_ATOMS - 1) * (MAX_BRANCH_TRIPLE_OUTPUT_ATOMS - 2) / 2;
pub const MAX_BRANCH_TRIPLE_PROPOSALS: usize = 1;

fn split_count(parts: usize, branches: usize) -> usize {
    (1..branches).fold(1usize, |count, i| count.saturating_mul(parts - i) / i)
}

fn integer_splits(amount: &BigUint, parts: usize, branches: usize) -> Vec<Vec<BigUint>> {
    fn visit(
        boundaries: &[BigUint],
        left: usize,
        start: usize,
        prefix: &mut Vec<BigUint>,
        out: &mut Vec<Vec<BigUint>>,
    ) {
        let end = boundaries.len() - 1;
        if left == 1 {
            prefix.push(&boundaries[end] - &boundaries[start]);
            out.push(prefix.clone());
            prefix.pop();
            return;
        }
        for next in start + 1..=end - left + 1 {
            prefix.push(&boundaries[next] - &boundaries[start]);
            visit(boundaries, left - 1, next, prefix, out);
            prefix.pop();
        }
    }
    let boundaries = (0..=parts).map(|i| amount * i / parts).collect::<Vec<_>>();
    let mut out = Vec::new();
    visit(
        &boundaries,
        branches,
        0,
        &mut Vec::with_capacity(branches),
        &mut out,
    );
    out
}

pub(super) fn exhaustive_splits(
    amount: &BigUint,
    branches: usize,
    limit: usize,
) -> Option<Vec<Vec<BigUint>>> {
    let parts = amount.to_usize()?;
    if parts < branches {
        return Some(Vec::new());
    }
    if !(2..=crate::MAX_SPLITS).contains(&branches)
        || parts > LARGE_BRANCH_PARTS
        || split_count(parts, branches) > limit
    {
        return None;
    }
    Some(integer_splits(amount, parts, branches))
}

fn grid_parts(max_parts: usize, branches: usize, rows: usize, stats: &mut SearchStats) -> Option<usize> {
    let parts = (branches..=max_parts)
        .rev()
        .find(|&parts| split_count(parts, branches) <= rows);
    if max_parts >= branches && parts != Some(max_parts) {
        stats.branch_truncated = true;
    }
    parts
}

pub(super) fn ordered_grid(
    amount: &BigUint,
    branches: usize,
    stats: &mut SearchStats,
) -> Vec<Vec<BigUint>> {
    if !(2..=crate::MAX_SPLITS).contains(&branches) {
        return Vec::new();
    }
    let max_parts = amount
        .to_usize()
        .unwrap_or(usize::MAX)
        .min(LARGE_BRANCH_PARTS);
    // One complete replay for the baseline, plus one per grid row. Each
    // replay executes the branches and the merged segment.
    let rows = BRANCH_EVALUATIONS / (branches + 1) - 1;
    let Some(parts) = grid_parts(max_parts, branches, rows, stats) else {
        return Vec::new();
    };
    integer_splits(amount, parts, branches)
}

pub(super) fn branches_share_pool(branches: &[&[Edge]]) -> bool {
    let mut physical = BTreeSet::new();
    branches
        .iter()
        .flat_map(|path| path.iter())
        .any(|edge| !physical.insert(edge.pool_id.as_str()))
}

/// Only called for a disjoint fork after the ordinary branch search. Avoid
/// repeating its exhaustive integer grid when every positive split fit.
pub(super) fn triple_total(
    amount: &BigUint,
    branches: &[&[Edge]],
    exact_out: bool,
) -> Option<usize> {
    let total = amount.to_usize()?;
    let limit = if exact_out {
        MAX_BRANCH_TRIPLE_OUTPUT_ATOMS
    } else {
        MAX_BRANCH_TRIPLE_ATOMS
    };
    (branches.len() == 3
        && (3..=limit).contains(&total)
        && split_count(total, 3) > BRANCH_EVALUATIONS / 3 - 1
        && branches.iter().all(|path| (1..=MAX_BRANCH_TRIPLE_HOPS).contains(&path.len())))
        .then_some(total)
}

pub(super) fn triple_seed(
    total: usize,
    branches: &[&[Edge]],
    state: &BTreeMap<String, Pool>,
    exact_out: bool,
    can_continue: &dyn Fn() -> bool,
) -> Option<Vec<BigUint>> {
    let quantity = if exact_out { Quantity::Output } else { Quantity::Input };
    let mut prices = Vec::with_capacity(3);
    for branch in branches {
        if !can_continue() {
            return None;
        }
        prices.push(crate::search::independent_v2_prices(
            state, branch, quantity, total - 2, can_continue,
        )?);
    }
    let mut best = None;
    for a in 1..total - 1 {
        if !can_continue() {
            return None;
        }
        let Some(first) = prices[0][a] else { continue };
        for b in 1..total - a {
            if b % 128 == 0 && !can_continue() {
                return None;
            }
            let c = total - a - b;
            let (Some(second), Some(third)) = (prices[1][b], prices[2][c]) else { continue };
            let Some(sum) = first.checked_add(second).and_then(|n| n.checked_add(third)) else {
                continue;
            };
            let cost = if exact_out { sum } else { u128::MAX - sum };
            if best.is_none_or(|(old, _)| cost < old) {
                best = Some((cost, [a, b, c]));
            }
        }
    }
    best.map(|(_, shares)| shares.into_iter().map(BigUint::from).collect())
}

pub(super) fn branch_curve(state: &BTreeMap<String, Pool>, edges: &[Edge]) -> Option<Curve> {
    let mut curve = Curve {
        output: BigUint::one(),
        input: BigUint::one(),
        curvature: BigUint::zero(),
    };
    for edge in edges {
        let pool = state.get(&edge.pool_id)?;
        let swap = pool.v2.as_ref()?.swap.as_ref()?;
        if swap.raw_balance0 != pool.reserve0 || swap.raw_balance1 != pool.reserve1 {
            return None;
        }
        let (from, to) = if edge.zero_for_one {
            (&pool.reserve0.0, &pool.reserve1.0)
        } else {
            (&pool.reserve1.0, &pool.reserve0.0)
        };
        if from.is_zero() || to.is_zero() {
            return None;
        }
        // These branch paths have already been restricted to standard V2
        // swap ledgers. Compose each pool's unrounded 997/1000 curve.
        let denominator = from * 1000u32;
        curve.curvature = &denominator * &curve.curvature + &curve.output * 997u32;
        curve.output *= to * 997u32;
        curve.input *= denominator;
    }
    Some(curve)
}

pub(super) fn refine(
    amount: &BigUint,
    original: &[BigUint],
    branches: &[&[Edge]],
    state: &BTreeMap<String, Pool>,
    funds: Option<Funds<'_>>,
    stats: &mut SearchStats,
    can_continue: &impl Fn() -> bool,
) -> Option<Vec<BigUint>> {
    let count = branches.len();
    if !can_continue()
        || !(2..=crate::MAX_SPLITS).contains(&count)
        || original.len() != count
        || branches_share_pool(branches)
    {
        return None;
    }
    let remaining = BRANCH_EVALUATIONS - stats.branch_evaluations;
    if remaining / count < 2 {
        stats.branch_truncated = true;
        return None;
    }
    let reverse = funds.is_some();
    // Only the untouched pools in each isolated branch are needed.
    let branch_state = |path: &[Edge]| {
        path.iter()
            .map(|edge| Some((edge.pool_id.clone(), state.get(&edge.pool_id)?.clone())))
            .collect::<Option<BTreeMap<_, _>>>()
    };
    let branch_states = branches
        .iter()
        .map(|path| branch_state(path))
        .collect::<Option<Vec<_>>>()?;
    let replay = |pools: &BTreeMap<_, _>, path: &[Edge], units: BigUint| {
        if units.is_zero() {
            return None;
        }
        let mut pools = pools.clone();
        let amount = Amount::checked(units).ok()?;
        if let Some(funds) = funds {
            let quote = exact_out::evaluate_path(&mut pools, path, &amount, funds).ok()?;
            (quote.amount_out == amount && quote.target_output.is_none())
                .then_some(quote.amount_in.0)
        } else {
            let output = evaluate_path(&mut pools, path, &amount).ok()?;
            (!output.0.is_zero()).then_some(output.0)
        }
    };
    let available = remaining / count - 1;
    let atom_parts = amount.to_usize().filter(|&n| {
        (count..=available + count - 1).contains(&n) && split_count(n, count) <= available
    });
    let mut proposals = vec![original.to_vec()];
    if let Some(parts) = atom_parts {
        proposals.extend(integer_splits(amount, parts, count));
    } else {
        let curves = branches
            .iter()
            .map(|path| branch_curve(state, path))
            .collect::<Option<Vec<_>>>();
        if let Some(curves) = curves {
            let best = curves
                .iter()
                .max_by(|a, b| (&a.output * &b.input).cmp(&(&b.output * &a.input)))?;
            let quantity = if reverse {
                Quantity::Output
            } else {
                Quantity::Input
            };
            proposals.extend(
                reserve_curve_bound::split_proposals(
                    &curves,
                    (&best.output, &best.input),
                    amount,
                    quantity,
                    count,
                    can_continue,
                )
                .into_iter()
                .filter(|proposal| proposal.len() == count)
                .map(|proposal| proposal.into_iter().map(|(_, units)| units).collect()),
            );
        }
        // For large amounts, give other fork/join sites a share of the
        // graph's evaluation budget as well.
        let grid_budget = (remaining / count)
            .saturating_sub(proposals.len())
            .min(LARGE_BRANCH_PARTS);
        let max_parts = amount
            .to_usize()
            .unwrap_or(usize::MAX)
            .min(LARGE_BRANCH_PARTS);
        if let Some(parts) = grid_parts(max_parts, count, grid_budget, stats) {
            proposals.extend(integer_splits(amount, parts, count));
        }
    }

    let evaluate = |proposal: &[BigUint], stats: &mut SearchStats| {
        stats.branch_evaluations += count;
        branches
            .iter()
            .zip(&branch_states)
            .zip(proposal)
            .map(|((path, branch), units)| replay(branch, path, units.clone()))
            .sum::<Option<BigUint>>()
    };
    let improves = |candidate: &BigUint, current: &BigUint| {
        if reverse {
            candidate < current
        } else {
            candidate > current
        }
    };
    let mut best: Option<(Vec<BigUint>, BigUint)> = None;
    let mut seen = BTreeSet::new();
    for proposal in proposals {
        if !can_continue() {
            return None;
        }
        if seen.insert(proposal.clone()) {
            if BRANCH_EVALUATIONS - stats.branch_evaluations < count {
                stats.branch_truncated = true;
                break;
            }
            if let Some(objective) = evaluate(&proposal, stats) {
                if best
                    .as_ref()
                    .is_none_or(|(_, old)| improves(&objective, old))
                {
                    best = Some((proposal, objective));
                }
            }
        }
    }
    let (mut units, mut objective) = best?;
    if atom_parts.is_none() {
        // Integer settlement can favor a neighbor of the smooth optimum
        // or grid winner. Check one atom across each ordered branch pair.
        let center = units.clone();
        let atom = BigUint::one();
        'neighbors: for (donor, share) in center.iter().enumerate() {
            if share <= &atom {
                continue;
            }
            for receiver in (0..count).filter(|&receiver| receiver != donor) {
                if !can_continue() {
                    return None;
                }
                let mut proposal = center.clone();
                proposal[donor] -= &atom;
                proposal[receiver] += &atom;
                if seen.insert(proposal.clone()) {
                    if BRANCH_EVALUATIONS - stats.branch_evaluations < count {
                        stats.branch_truncated = true;
                        break 'neighbors;
                    }
                    if let Some(candidate) = evaluate(&proposal, stats) {
                        if improves(&candidate, &objective) {
                            (units, objective) = (proposal, candidate);
                        }
                    }
                }
            }
        }
    }
    (units != original).then_some(units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triple_limits_apply_to_branch_units_by_direction() {
        let edges = ["a", "b", "c"].map(|id| Edge {
            orca_two_hop: false,
            pool_id: id.into(),
            protocol: "uniswap-v2-complete".into(),
            zero_for_one: true,
            from_token: None,
            to: "out".into(),
        });
        let branches = edges.each_ref().map(std::slice::from_ref);
        for (out, limit, estimates) in [(false, 128usize, 8001), (true, 512, 130305)] {
            assert_eq!(triple_total(&limit.into(), &branches, out), Some(limit));
            assert_eq!(triple_total(&(limit + 1).into(), &branches, out), None);
            assert_eq!(split_count(limit, 3), estimates);
        }
        assert_eq!(triple_total(&(BigUint::one() << 200usize), &branches, true), None);
    }

    #[test]
    fn branch_grids_report_only_capacity_limited_resolution() {
        let mut stats = SearchStats::default();
        assert_eq!(grid_parts(12, 3, 55, &mut stats), Some(12));
        assert!(!stats.branch_truncated);
        assert_eq!(grid_parts(12, 3, 54, &mut stats), Some(11));
        assert!(stats.branch_truncated);

        let mut ordered = SearchStats::default();
        let amount = BigUint::from(1000u32);
        assert_eq!(ordered_grid(&amount, 2, &mut ordered).len(), 31);
        assert!(!ordered.branch_truncated);
        assert_eq!(ordered_grid(&amount, 3, &mut ordered).len(), 55);
        assert!(ordered.branch_truncated);
    }

    #[test]
    fn three_branch_integer_splits_are_positive_unique_and_exhaustive() {
        let total = BigUint::from(6u32);
        let actual = integer_splits(&total, 6, 3)
            .into_iter()
            .collect::<BTreeSet<_>>();
        let expected = (1..=4u32)
            .flat_map(|a| (1..=5 - a).map(move |b| vec![a, b, 6 - a - b]))
            .map(|parts| parts.into_iter().map(BigUint::from).collect())
            .collect::<BTreeSet<Vec<_>>>();
        assert_eq!(split_count(6, 3), expected.len());
        assert_eq!(actual, expected);
    }
}
