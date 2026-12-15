//! Cheap seed ranking only. A merged earlier trade approximates the shared
//! reserves. Never use this score as a quote or an objective bound.
use super::{Quantity, MAX_SHARED_PAIR_ATOMS};
use num_traits::ToPrimitive;
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{v2_swap, Pool, Result};
use xone_routing::Edge;

const ORDERS: [[usize; 3]; 6] = [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
];
pub const MAX_SHARED_V2_TRIPLE_HOPS: usize = 3;
pub const MAX_SHARED_V2_TRIPLE_PROPOSALS: usize = ORDERS.len();
pub const MAX_SHARED_V2_TRIPLE_ESTIMATES: usize =
    ORDERS.len() * (MAX_SHARED_PAIR_ATOMS - 1) * (MAX_SHARED_PAIR_ATOMS - 2) / 2;
pub const MAX_SHARED_V2_PAIR_PROPOSALS: usize = ORDERS.len();
pub const MAX_SHARED_V2_PAIR_ESTIMATES: usize = ORDERS.len() * (MAX_SHARED_PAIR_ATOMS - 1);

#[derive(Clone, Copy)]
struct Step {
    x: u128,
    y: u128,
    shared: bool,
}

impl Step {
    fn from_pool(pool: &Pool, edge: &Edge, shared: bool) -> Option<Self> {
        let state = pool.v2.as_ref()?.swap.as_ref()?;
        if pool.protocol != v2_swap::PROFILE
            || pool.token_behavior != "standard"
            || state.raw_balance0 != pool.reserve0
            || state.raw_balance1 != pool.reserve1
            || pool.fee_numerator != 3
            || pool.fee_denominator != 1000
            || !state.unlocked
        {
            return None;
        }
        let a = pool.reserve0.0.to_u128()?;
        let b = pool.reserve1.0.to_u128()?;
        let (x, y) = if edge.zero_for_one { (a, b) } else { (b, a) };
        Some(Self { x, y, shared })
    }

    fn exchange(self, n: u128, quantity: Quantity) -> Option<u128> {
        let value = match quantity {
            Quantity::Input => {
                let paid = n.checked_mul(997)?;
                paid.checked_mul(self.y)?
                    .checked_div(self.x.checked_mul(1000)?.checked_add(paid)?)?
            }
            Quantity::Output => self
                .x
                .checked_mul(n)?
                .checked_mul(1000)?
                .checked_div(self.y.checked_sub(n)?.checked_mul(997)?)?
                .checked_add(1)?,
        };
        (value > 0).then_some(value)
    }

    fn fill(mut self, n: u128, quantity: Quantity, prior: &mut u128) -> Option<u128> {
        if self.shared {
            if *prior != 0 {
                let opposite = self.exchange(*prior, quantity)?;
                let (sold, bought) = match quantity {
                    Quantity::Input => (*prior, opposite),
                    Quantity::Output => (opposite, *prior),
                };
                self.x = self.x.checked_add(sold)?;
                self.y = self.y.checked_sub(bought)?;
            }
            // n is in the specified units at this hop, not at the request boundary.
            *prior = prior.checked_add(n)?;
        }
        self.exchange(n, quantity)
    }
}

type Branches = [Vec<Step>; 3];
type Proposal = [(usize, usize); 3];

fn branches(
    paths: [&[Edge]; 3],
    pools: &BTreeMap<&str, &Pool>,
    quantity: Quantity,
) -> Option<Branches> {
    let common = [paths[0].first()?, paths[0].last()?]
        .into_iter()
        .find(|edge| {
            paths.iter().all(|p| p.first() == Some(edge))
                || paths.iter().all(|p| p.last() == Some(edge))
        })?;
    let mut used = BTreeSet::new();
    let mut routes = Branches::default();
    for (path, route) in paths.into_iter().zip(&mut routes) {
        let mut matched = false;
        for edge in path {
            let shared = edge.pool_id == common.pool_id;
            if shared {
                if matched || edge != common {
                    return None;
                }
                matched = true;
            } else if !used.insert(&edge.pool_id) {
                return None;
            }
            route.push(Step::from_pool(pools.get(edge.pool_id.as_str())?, edge, shared)?);
        }
        if matches!(quantity, Quantity::Output) {
            route.reverse();
        }
    }
    Some(routes)
}

/// For disjoint paths below a merged prefix or above a merged suffix, each
/// branch amount can be priced once. Missing entries never seed a replay.
pub(crate) fn independent_v2_prices(
    pools: &BTreeMap<String, Pool>,
    path: &[Edge],
    quantity: Quantity,
    max_units: usize,
    can_continue: &dyn Fn() -> bool,
) -> Option<Vec<Option<u128>>> {
    let mut steps = path.iter()
        .map(|edge| Step::from_pool(pools.get(&edge.pool_id)?, edge, false))
        .collect::<Option<Vec<_>>>()?;
    if matches!(quantity, Quantity::Output) {
        steps.reverse();
    }
    let mut prices = Vec::with_capacity(max_units + 1);
    prices.push(None);
    for units in 1..=max_units {
        if units % 128 == 0 && !can_continue() {
            return None;
        }
        prices.push(steps.iter().try_fold(units as u128, |n, step| step.exchange(n, quantity)));
    }
    Some(prices)
}

fn rank<const N: usize>(
    routes: &Branches,
    plan: [(usize, usize); N],
    quantity: Quantity,
) -> Option<(u128, usize, [(usize, usize); N])> {
    let mut prior = 0;
    let mut sum = 0u128;
    let mut squares = 0;
    for (index, amount) in plan {
        let value = routes[index]
            .iter()
            .try_fold(amount as u128, |n, step| step.fill(n, quantity, &mut prior))?;
        sum = sum.checked_add(value)?;
        squares += amount * amount;
    }
    let cost = match quantity {
        Quantity::Input => u128::MAX - sum,
        Quantity::Output => sum,
    };
    Some((cost, squares, plan))
}

pub(super) fn propose(
    pools: &[Pool],
    paths: [&[Edge]; 3],
    total: usize,
    quantity: Quantity,
    include_pairs: bool,
    check: impl Fn() -> Result<()>,
) -> Result<Vec<Vec<(usize, usize)>>> {
    if !(3..=MAX_SHARED_PAIR_ATOMS).contains(&total)
        || paths.iter().any(|p| {
            !(2..=MAX_SHARED_V2_TRIPLE_HOPS).contains(&p.len())
                || p.iter().any(|e| e.protocol != v2_swap::PROFILE)
        })
    {
        return Ok(Vec::new());
    }
    let ids: BTreeSet<_> = paths
        .iter()
        .flat_map(|p| p.iter().map(|e| e.pool_id.as_str()))
        .collect();
    let mut selected = BTreeMap::new();
    for chunk in pools.chunks(64) {
        check()?;
        for pool in chunk {
            let id = pool.pool_id.as_str();
            if ids.contains(id) && selected.insert(id, pool).is_some() {
                return Ok(Vec::new());
            }
        }
    }
    let Some(routes) = branches(paths, &selected, quantity) else {
        return Ok(Vec::new());
    };
    let (triples, count) = scan(&routes, total, quantity, &check)?;
    debug_assert!(count <= MAX_SHARED_V2_TRIPLE_ESTIMATES);
    let mut proposals: Vec<_> = triples.into_iter().map(Vec::from).collect();
    if include_pairs {
        let (pairs, count) = scan_pairs(&routes, total, quantity, check)?;
        debug_assert!(count <= MAX_SHARED_V2_PAIR_ESTIMATES);
        proposals.extend(pairs.into_iter().map(Vec::from));
    }
    Ok(proposals)
}

// Each two-element prefix of ORDERS is a distinct ordered pair. Its second
// branch only has one earlier fill, so the shared reserve update is exact.
fn scan_pairs(
    routes: &Branches,
    total: usize,
    quantity: Quantity,
    check: impl Fn() -> Result<()>,
) -> Result<(Vec<[(usize, usize); 2]>, usize)> {
    let mut proposals = Vec::with_capacity(MAX_SHARED_V2_PAIR_PROPOSALS);
    let mut count = 0;
    for [a, b, _] in ORDERS {
        check()?;
        let mut best = None;
        for first in 1..total {
            count += 1;
            let plan = [(a, first), (b, total - first)];
            if let Some(candidate) = rank(routes, plan, quantity) {
                if best.is_none_or(|old| candidate < old) {
                    best = Some(candidate);
                }
            }
        }
        if let Some((_, _, plan)) = best {
            proposals.push(plan);
        }
    }
    check()?;
    Ok((proposals, count))
}

fn scan(
    routes: &Branches,
    total: usize,
    quantity: Quantity,
    check: impl Fn() -> Result<()>,
) -> Result<(Vec<Proposal>, usize)> {
    let mut proposals = Vec::with_capacity(ORDERS.len());
    let mut count = 0;
    for [a, b, c] in ORDERS {
        let mut best = None;
        for first in 1..total - 1 {
            check()?;
            for second in 1..total - first {
                let plan = [(a, first), (b, second), (c, total - first - second)];
                count += 1;
                if let Some(candidate) = rank(routes, plan, quantity) {
                    if best.is_none_or(|old| candidate < old) {
                        best = Some(candidate);
                    }
                }
            }
        }
        if let Some((_, _, plan)) = best {
            proposals.push(plan);
        }
    }
    check()?;
    Ok((proposals, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn routes() -> Branches {
        [300, 250, 275].map(|reserve| {
            let branch = Step {
                x: reserve,
                y: reserve,
                shared: false,
            };
            vec![
                Step {
                    x: 450,
                    y: 450,
                    shared: true,
                },
                branch,
                branch,
            ]
        })
    }

    #[test]
    fn maximum_estimates_and_cancellation() {
        let routes = routes();
        let checks = Cell::new(0);
        let (plans, count) = scan(&routes, 128, Quantity::Output, || {
            checks.set(checks.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(plans.len(), MAX_SHARED_V2_TRIPLE_PROPOSALS);
        assert_eq!(count, 48_006);
        assert_eq!(count, MAX_SHARED_V2_TRIPLE_ESTIMATES);
        assert_eq!(checks.get(), 6 * 126 + 1);
        checks.set(0);
        assert!(scan(&routes, 128, Quantity::Input, || {
            checks.set(checks.get() + 1);
            if checks.get() == 3 {
                return Err(xone_domain::err("CANCELLED"));
            }
            Ok(())
        })
        .is_err());
        assert_eq!(checks.get(), 3);
    }

    #[test]
    fn deferred_pair_threshold_preserves_the_triple_queue() {
        use crate::constant_product_bound::tests::{edge, pool};
        use crate::search::DeferredTriple;

        let shared = pool();
        let branches = ["a", "b", "c"].map(|id| {
            let mut branch = pool();
            branch.pool_id = id.into();
            branch.token0 = shared.token1.clone();
            branch.token1 = "target".into();
            branch
        });
        let paths = branches
            .each_ref()
            .map(|branch| [edge(&shared, true), edge(branch, true)]);
        let pools = [shared].into_iter().chain(branches).collect::<Vec<_>>();
        for quantity in [Quantity::Input, Quantity::Output] {
            let queued = |remaining| {
                let mut pending = Vec::new().into_iter();
                DeferredTriple {
                    pools: &pools,
                    paths: paths.each_ref().map(|path| path.as_slice()),
                    eligible: [0, 2, 3],
                    atoms: 53,
                    parts: 5,
                    quantity,
                }
                .queue(&mut pending, remaining, &mut BTreeSet::new(), || Ok(()))
                .unwrap();
                pending.collect::<Vec<_>>()
            };
            let old = queued(11);
            let extended = queued(12);
            assert_eq!(old.len(), 6);
            assert!(old.iter().all(|plan| plan.len() == 3));
            assert_eq!(extended.len(), 12);
            assert_eq!(extended[..6], old);
            for (plan, [a, b, _]) in extended[6..].iter().zip(ORDERS) {
                assert_eq!(plan.len(), 2);
                assert_eq!([plan[0].0, plan[1].0], [[0, 2, 3][a], [0, 2, 3][b]]);
            }
        }
    }

    #[test]
    fn all_six_pair_orders_are_bounded_and_cancellable() {
        let routes = routes();
        let (plans, count) = scan_pairs(&routes, 128, Quantity::Input, || Ok(())).unwrap();
        assert_eq!(count, 762);
        assert_eq!(count, MAX_SHARED_V2_PAIR_ESTIMATES);
        assert_eq!(plans.len(), MAX_SHARED_V2_PAIR_PROPOSALS);
        for (plan, [a, b, _]) in plans.iter().zip(ORDERS) {
            assert_eq!([plan[0].0, plan[1].0], [a, b]);
            assert_eq!(plan[0].1 + plan[1].1, 128);
        }
        let checks = Cell::new(0);
        assert!(scan_pairs(&routes, 128, Quantity::Output, || {
            checks.set(checks.get() + 1);
            if checks.get() == 4 {
                return Err(xone_domain::err("CANCELLED"));
            }
            Ok(())
        })
        .is_err());
        assert_eq!(checks.get(), 4);
    }

    #[test]
    fn two_branch_seeds_recover_asymmetric_reverse_quotes() {
        // Reverse direction of the seven-pool API oracle, in traversal order.
        let reverse = |[(shared_x, shared_y), a, b, c, d, e, f]: [(u128, u128); 7]| {
            [[b, a], [d, c], [f, e]].map(|hops| {
                let mut route: Vec<_> = hops
                    .into_iter()
                    .map(|(x, y)| Step {
                        x,
                        y,
                        shared: false,
                    })
                    .collect();
                route.push(Step {
                    x: shared_x,
                    y: shared_y,
                    shared: true,
                });
                route
            })
        };
        let price = reverse([
            (468, 450),
            (346, 300),
            (292, 330),
            (240, 298),
            (280, 238),
            (307, 268),
            (294, 282),
        ]);
        let bottleneck = reverse([
            (235, 245),
            (755, 730),
            (710, 745),
            (705, 675),
            (690, 695),
            (816, 830),
            (840, 810),
        ]);
        for (mut routes, total, quantity, best) in [
            (price.clone(), 38, Quantity::Output, 52),
            (price, 47, Quantity::Input, u128::MAX - 35),
            (bottleneck, 42, Quantity::Output, 54),
        ] {
            if matches!(quantity, Quantity::Output) {
                for route in &mut routes {
                    route.reverse();
                }
            }
            let (plans, _) = scan_pairs(&routes, total, quantity, || Ok(())).unwrap();
            let score = plans
                .into_iter()
                .map(|p| rank(&routes, p, quantity).unwrap().0)
                .min();
            assert_eq!(score, Some(best));
        }
    }

    #[test]
    fn shared_quantity_at_hop_and_checked_arithmetic() {
        let mut paths = routes();
        let (plans, _) = scan(&paths, 42, Quantity::Input, || Ok(())).unwrap();
        assert!(plans.contains(&[(0, 18), (1, 10), (2, 14)]));
        for path in &mut paths {
            path.reverse();
        }
        let (plans, _) = scan(&paths, 77, Quantity::Input, || Ok(())).unwrap();
        assert!(plans.contains(&[(1, 26), (0, 35), (2, 16)]));
        let step = Step {
            x: 997,
            y: 3,
            shared: true,
        };
        assert_eq!(step.exchange(1, Quantity::Output), Some(501));
        assert_eq!(step.exchange(3, Quantity::Output), None);
        assert_eq!(step.exchange(u128::MAX, Quantity::Input), None);
        let mut prior = u128::MAX;
        assert_eq!(step.fill(1, Quantity::Output, &mut prior), None);
    }
}
