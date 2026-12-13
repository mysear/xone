//! Fee steps can be thousands of atoms apart. Probe their endpoints near
//! the continuous split, then let the normal budgeted replay price each plan.
use super::{ReserveSplitRoute, MAX_V3_ROUNDING_BOUNDARIES, MAX_V3_ROUNDING_PROPOSALS};
use crate::constant_product_bound::{shared_curve_starts, PoolIndex};
use crate::reserve_curve_bound::{equal_marginal_split, split_proposals_limited, Curve, Quantity};
use num_bigint::BigUint;
use num_traits::Zero;
use std::collections::BTreeMap;
use xone_domain::{slipstream_context, v3::V3State, Amount, Pool};
use xone_routing::Edge;

const DENOMINATOR: u64 = 1_000_000;

struct Leg {
    curve: Curve,
    fee: u64,
}

impl Leg {
    // Use virtual reserves at the current price, without fees. Crossing a
    // tick or rounding sqrt prices can change the result, so this estimate
    // only orders proposals. It never bounds or substitutes for a quote.
    fn new(pool: &Pool, zero_for_one: bool) -> Option<Self> {
        if !matches!(pool.protocol.as_str(), "uniswap-v3" | "pancake-v3")
            || pool.fee_denominator != DENOMINATOR
            || !(1..DENOMINATOR).contains(&pool.fee_numerator)
        {
            return None;
        }
        Self::from_state(pool.v3.as_ref()?, zero_for_one, pool.fee_numerator)
    }

    fn from_state(state: &V3State, zero_for_one: bool, fee: u64) -> Option<Self> {
        let price = &state.sqrt_price_x96.0;
        let liquidity = &state.liquidity.0;
        if price.is_zero() || liquidity.is_zero() {
            return None;
        }
        let token0 = liquidity << 192usize;
        let token1 = liquidity * price * price;
        let (input, output) = if zero_for_one {
            (token0, token1)
        } else {
            (token1, token0)
        };
        Some(Self {
            curve: Curve {
                input,
                output,
                curvature: price << 96usize,
            },
            fee,
        })
    }

    fn with_fee(&self) -> Curve {
        let kept = DENOMINATOR - self.fee;
        Curve {
            output: &self.curve.output * kept,
            input: &self.curve.input * DENOMINATOR,
            curvature: &self.curve.curvature * kept,
        }
    }

    fn gross(&self, amount: &BigUint, quantity: Quantity) -> Option<BigUint> {
        let kept = DENOMINATOR - self.fee;
        match quantity {
            Quantity::Input => self
                .curve
                .branch_total(&(amount * kept / DENOMINATOR), quantity),
            Quantity::Output => {
                let net = self.curve.branch_total(amount, quantity)?;
                Some((net * DENOMINATOR + (kept - 1)) / kept)
            }
        }
    }

    fn endpoints(&self, amount: &BigUint, quantity: Quantity) -> Option<[BigUint; 2]> {
        if self.fee == 0 {
            return None;
        }
        // For ExactIn the fee is ceil(gross * f / D). For ExactOut
        // it is ceil(net * f / (D-f)), where net enters the pool.
        let (input, denominator) = match quantity {
            Quantity::Input => (amount.clone(), DENOMINATOR),
            Quantity::Output => (
                self.curve.branch_total(amount, quantity)?,
                DENOMINATOR - self.fee,
            ),
        };
        let k = input * self.fee / denominator;
        let mut points = [
            &k * denominator / self.fee,
            (k + 1u8) * denominator / self.fee,
        ];
        if matches!(quantity, Quantity::Output) {
            for point in &mut points {
                *point = self.curve.branch_total(point, Quantity::Input)?;
            }
        }
        Some(points)
    }
}

pub(super) fn base_leg<'p>(
    pools: &BTreeMap<&str, &'p Pool>,
    edge: &xone_routing::Edge,
) -> Option<(&'p Pool, bool)> {
    if !matches!(
        edge.protocol.as_str(),
        slipstream_context::PROFILE | "uniswap-v3"
    ) {
        return None;
    }
    let pool = *pools.get(edge.pool_id.as_str())?;
    let endpoint = if edge.zero_for_one {
        &pool.token1
    } else {
        &pool.token0
    };
    (pool.chain_key == "evm:8453"
        && pool.protocol == edge.protocol
        && pool.token_behavior == "standard"
        && pool.multi_asset.is_none()
        && !super::transfers_managed_bpt(pool, pools)
        && &edge.to == endpoint)
        .then_some((pool, edge.zero_for_one))
}

// The view fee is specific to the origin of the captured Slipstream state.
// It supplies only a starting split. The usual ordered evaluation still
// enforces caller eligibility, tick crossings and the actual charged fees.
pub(super) fn base_pair(
    (left, (a, zero)): (usize, (&Pool, bool)),
    (right, (b, other_zero)): (usize, (&Pool, bool)),
    total: &BigUint,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    if a.protocol == b.protocol
        || a.pool_id == b.pool_id
        || zero != other_zero
        || a.token0 != b.token0
        || a.token1 != b.token1
    {
        return Vec::new();
    }
    let leg = |pool: &Pool| {
        if pool.protocol == slipstream_context::PROFILE {
            let view = pool.slipstream_context.as_ref()?;
            let fee = u64::from(view.view_swap_fee);
            if fee >= DENOMINATOR || view.view_origin.is_empty() {
                return None;
            }
            Leg::from_state(&view.core, zero, fee)
        } else {
            Leg::new(pool, zero)
        }
    };
    let (Some(a), Some(b)) = (leg(a), leg(b)) else {
        return Vec::new();
    };
    active_pair((&a, left), (&b, right), total, quantity, can_continue)
        .into_iter()
        .take(super::MAX_BASE_MIXED_V3_PROPOSALS)
        .collect()
}

// The maximum reachable liquidity used for the reserve bound may only be
// available past a distant tick. Prefer the active band for the first replay.
fn active_pair(
    (a, left): (&Leg, usize),
    (b, right): (&Leg, usize),
    total: &BigUint,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    let Some((x, _)) =
        equal_marginal_split(&a.with_fee(), &b.with_fee(), total, quantity, &can_continue)
    else {
        return Vec::new();
    };
    let y = total - &x;
    if x.is_zero() || y.is_zero() || !can_continue() {
        return Vec::new();
    }
    let mut plans = vec![vec![(left, x.clone()), (right, y.clone())]];
    plans.extend(rounded_neighbors(
        (a, left, &x),
        (b, right, &y),
        quantity,
        can_continue,
    ));
    plans
}

pub(super) fn ordinary_v3(edge: &Edge) -> bool {
    matches!(edge.protocol.as_str(), "uniswap-v3" | "pancake-v3")
}

// Compose only paths admitted by the reserve scan. The active band can
// end during a fill, so these curves never reach the optimality proof.
fn active_curve(
    index: &PoolIndex<'_>,
    edges: &[Edge],
    can_continue: impl Fn() -> bool,
) -> Option<Curve> {
    let mut path = Curve {
        input: 1u8.into(),
        output: 1u8.into(),
        curvature: BigUint::zero(),
    };
    for edge in edges {
        if !can_continue() {
            return None;
        }
        let step = if ordinary_v3(edge) {
            let pool = index.pools_by_id().get(edge.pool_id.as_str())?;
            Leg::new(pool, edge.zero_for_one)?.with_fee()
        } else {
            index.split_step_curve(edge, &can_continue)?
        };
        // For f(x) = Ax/(B+Cx), compose step(path(x)) in route order.
        path.curvature = &step.input * path.curvature + step.curvature * &path.output;
        path.input *= step.input;
        path.output *= step.output;
    }
    Some(path)
}

pub(super) fn active_shared_starts(
    index: &PoolIndex<'_>,
    branches: [&[Edge]; 2],
    specified_segment: Option<&[Edge]>,
    amount: &Amount,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Option<[[BigUint; 2]; 2]> {
    if !can_continue()
        || !branches
            .into_iter()
            .chain(specified_segment)
            .flatten()
            .any(ordinary_v3)
    {
        return None;
    }
    // Strip the common edges before composing. Only a segment on the
    // specified side affects the units in which the branches compete.
    let left = active_curve(index, branches[0], &can_continue)?;
    let right = active_curve(index, branches[1], &can_continue)?;
    let shared = match specified_segment {
        Some(edges) => Some(active_curve(index, edges, &can_continue)?),
        None => None,
    };
    shared_curve_starts(
        &left,
        &right,
        shared.as_ref(),
        amount,
        quantity,
        can_continue,
    )
}

pub(super) fn active_routes(
    index: &PoolIndex<'_>,
    routes: &[&ReserveSplitRoute<'_>],
    total: &BigUint,
    quantity: Quantity,
    max_splits: usize,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    if !can_continue() || !routes.iter().any(|r| r.edges.iter().any(ordinary_v3)) {
        return Vec::new();
    }
    let mut curves = Vec::with_capacity(routes.len());
    for route in routes {
        let Some(path) = active_curve(index, route.edges, &can_continue) else {
            return Vec::new();
        };
        curves.push(path);
    }
    let Some(best) = curves
        .iter()
        .max_by(|a, b| (&a.output * &b.input).cmp(&(&b.output * &a.input)))
    else {
        return Vec::new();
    };
    split_proposals_limited(
        &curves,
        (&best.output, &best.input),
        total,
        quantity,
        max_splits,
        super::MAX_V3_ACTIVE_ROUTE_PROPOSALS,
        can_continue,
    )
}

pub(super) fn direct_pair(
    pools: &BTreeMap<&str, &Pool>,
    routes: &[&ReserveSplitRoute<'_>],
    total: &BigUint,
    reserve_center: Option<&[(usize, BigUint)]>,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    let leg = |i: usize| {
        let [edge] = routes.get(i)?.edges else {
            return None;
        };
        Leg::new(pools.get(edge.pool_id.as_str())?, edge.zero_for_one)
    };
    if routes.len() != 2 || !can_continue() {
        return Vec::new();
    }
    let (Some(a), Some(b)) = (leg(0), leg(1)) else {
        return Vec::new();
    };
    let mut plans = active_pair((&a, 0), (&b, 1), total, quantity, &can_continue);
    if plans.is_empty() && can_continue() {
        if let Some([(0, x), (1, y)]) = reserve_center {
            plans.push(vec![(0, x.clone()), (1, y.clone())]);
            plans.extend(rounded_neighbors(
                (&a, 0, x),
                (&b, 1, y),
                quantity,
                can_continue,
            ));
        }
    }
    plans
}

fn rounded_neighbors(
    (a, left, x): (&Leg, usize, &BigUint),
    (b, right, y): (&Leg, usize, &BigUint),
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Vec<Vec<(usize, BigUint)>> {
    let total = x + y;
    let score = |n: &BigUint| {
        let first = a.gross(n, quantity)?;
        let second = b.gross(&(&total - n), quantity)?;
        (!first.is_zero() && !second.is_zero()).then(|| first + second)
    };
    let Some(current) = score(x) else {
        return Vec::new();
    };
    let mut scored = Vec::with_capacity(MAX_V3_ROUNDING_BOUNDARIES);
    for (leg, amount, reverse) in [(a, x, false), (b, y, true)] {
        let Some(points) = leg.endpoints(amount, quantity) else {
            continue;
        };
        for point in points {
            if !can_continue() {
                return Vec::new();
            }
            if point.is_zero() || point >= total || &point == amount {
                continue;
            }
            let n = if reverse { &total - point } else { point };
            let Some(gross) = score(&n) else { continue };
            let gain = match quantity {
                Quantity::Input if gross > current => gross - &current,
                Quantity::Output if gross < current => &current - gross,
                _ => continue,
            };
            let distance = if &n < x { x - &n } else { &n - x };
            scored.push((std::cmp::Reverse(gain), distance, n));
        }
    }
    scored.sort_unstable();
    scored.dedup();
    scored
        .into_iter()
        .take(MAX_V3_ROUNDING_PROPOSALS)
        .map(|(_, _, n)| vec![(left, n.clone()), (right, &total - n)])
        .collect()
}

#[cfg(test)]
mod portfolio_tests;
#[cfg(test)]
mod shared_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::{off_grid_proposals, OptimizationLimits};
    use xone_domain::Amount;
    use xone_protocol_math::v3::{quote_exact_in, quote_exact_out};
    use xone_routing::Edge;

    pub(super) fn pool(fee: u64) -> Pool {
        let mut p: Pool =
            serde_json::from_str(include_str!("../../../../test/contracts/v3-state.json")).unwrap();
        p.pool_id = format!("0x{fee:040x}");
        p.fee_numerator = fee;
        let state = p.v3.as_mut().unwrap();
        state.ticks.retain(|t| t.tick.abs() == 600);
        state.liquidity = "1000000000".parse().unwrap();
        state.tick_spacing = if fee == 500 { 10 } else { 60 };
        let bit = (600 / state.tick_spacing) as usize;
        state.tick_words[0].bitmap = Amount(BigUint::from(1u8) << (256 - bit));
        state.tick_words[1].bitmap = Amount(BigUint::from(1u8) << bit);
        p
    }

    #[test]
    fn mixed_v3_v2_uses_active_depth_and_retains_the_reserve_fallback() {
        let mut v3 = pool(3000);
        for tick in &mut v3.v3.as_mut().unwrap().ticks {
            tick.liquidity_gross = "9000000000".parse().unwrap();
            tick.liquidity_net = (i64::from(tick.tick.signum()) * 9_000_000_000).to_string();
        }
        let snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json"))
                .unwrap();
        let mut v2 = snapshot.pools[0].clone();
        v2.token0.clone_from(&v3.token0);
        v2.token1.clone_from(&v3.token1);
        v2.reserve0 = "2000000000".parse().unwrap();
        v2.reserve1 = v2.reserve0.clone();
        let pools = [v3, v2];
        let edges = pools.each_ref().map(|p| {
            [Edge {
                orca_two_hop: false,
                from_token: None,
                protocol: p.protocol.clone(),
                pool_id: p.pool_id.clone(),
                zero_for_one: true,
                to: p.token1.clone(),
            }]
        });
        let paths = || edges.iter().map(|path| path.as_slice());
        let total = Amount(12_000_000u64.into());
        let limits = OptimizationLimits {
            parts: 20,
            max_splits: 2,
            max_evaluations: 12,
        };
        for quantity in [Quantity::Input, Quantity::Output] {
            let plans = off_grid_proposals(
                &pools,
                paths().enumerate(),
                &total,
                limits,
                quantity,
                || true,
            );
            // Price and fee are identical, so allocate in proportion to
            // 1:2 active depth, with 10:2 as the window-based fallback.
            let first = &plans[0][0].1;
            assert!((BigUint::from(3_999_999u64)..=BigUint::from(4_000_001u64)).contains(first));
            let reserve = PoolIndex::new(&pools).unwrap().reserve_split_proposals(
                paths(),
                &total,
                quantity,
                limits.max_splits,
                || true,
            );
            assert!(reserve[0][0].1 > BigUint::from(9_999_998u64));
            assert!(plans.contains(&reserve[0]));
            assert!(plans.len() <= reserve.len() + crate::MAX_V3_ACTIVE_ROUTE_PROPOSALS);
            assert!(plans.iter().all(|plan| &plan[0].1 + &plan[1].1 == total.0));
        }
    }

    #[test]
    fn base_active_pair_preserves_small_reverse_fills_and_honors_cutoff() {
        let source: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../test/contracts/slipstream-context-wire.json"
        ))
        .unwrap();
        let mut slip: Pool =
            serde_json::from_value(source["vectors"][0]["snapshot"]["pools"][0].clone()).unwrap();
        let mut uni = pool(500);
        // Model inputs from Base 63180533. The API archive replay separately
        // checks the complete states and caller-dependent swap semantics.
        slip.chain_key = "evm:8453".into();
        uni.chain_key.clone_from(&slip.chain_key);
        uni.token0.clone_from(&slip.token0);
        uni.token1.clone_from(&slip.token1);
        let ctx = slip.slipstream_context.as_mut().unwrap();
        ctx.view_swap_fee = 107;
        ctx.core.sqrt_price_x96 = "3231566789543128223010768".parse().unwrap();
        ctx.core.liquidity = "74011860228391170".parse().unwrap();
        let state = uni.v3.as_mut().unwrap();
        state.sqrt_price_x96 = "3231296745684788762824975".parse().unwrap();
        state.liquidity = "971592948612778915".parse().unwrap();
        let pools = [slip, uni];
        let edges = pools.each_ref().map(|p| {
            [Edge {
                orca_two_hop: false,
                from_token: None,
                protocol: p.protocol.clone(),
                pool_id: p.pool_id.clone(),
                zero_for_one: false,
                to: p.token0.clone(),
            }]
        });
        for (quantity, atoms) in [
            (Quantity::Input, 350_000_000u64),
            (Quantity::Output, 210_000_000_000_000_000),
        ] {
            let total = Amount(atoms.into());
            let proposals = off_grid_proposals(
                &pools,
                edges.iter().map(|p| p.as_slice()).enumerate(),
                &total,
                OptimizationLimits {
                    parts: 20,
                    max_splits: 2,
                    max_evaluations: 64,
                },
                quantity,
                || true,
            );
            let first = &proposals[0];
            assert_eq!(first.len(), 2);
            assert_eq!(first[1].0, 1);
            assert!(first[1].1 > BigUint::from(atoms / 50));
            assert!(first[1].1 < BigUint::from(atoms / 40));
            assert_eq!(&first[0].1 + &first[1].1, total.0);
            assert!(base_pair(
                (0, (&pools[0], false)),
                (1, (&pools[1], false)),
                &total.0,
                quantity,
                || false,
            )
            .is_empty());
        }
    }

    #[test]
    fn active_band_beats_the_reserve_center_and_twenty_part_grid_under_tight_budget() {
        use std::time::{Duration, Instant};
        use xone_routing::{exact_out::evaluate_path, Funds, PathQuote};

        let mut pools = [pool(3000), pool(500)];
        // Both full orders stay inside +/-600. Only the first pool has
        // another 99 trillion liquidity beyond either tick in the bitmap.
        let first = pools[0].v3.as_mut().unwrap();
        first.liquidity = "1000000000000".parse().unwrap();
        for tick in &mut first.ticks {
            tick.liquidity_gross = "99000000000000".parse().unwrap();
            tick.liquidity_net = (tick.tick.signum() as i64 * 99_000_000_000_000).to_string();
        }
        pools[1].v3.as_mut().unwrap().liquidity = "3700000000000".parse().unwrap();
        let total: Amount = "20000000000".parse().unwrap();
        let limits = OptimizationLimits {
            parts: 20,
            max_splits: 2,
            max_evaluations: 12,
        };
        let funds = Funds {
            sender: "0x000000000000000000000000000000000000dead",
            recipient: "0x000000000000000000000000000000000000beef",
        };
        let execution = crate::OptimizationExecution {
            budget: None,
            funds: Some(funds),
        };
        for zero in [true, false] {
            let edges = pools.each_ref().map(|p| {
                [Edge {
                    orca_two_hop: false,
                    from_token: None,
                    protocol: p.protocol.clone(),
                    pool_id: p.pool_id.clone(),
                    zero_for_one: zero,
                    to: if zero { &p.token1 } else { &p.token0 }.clone(),
                }]
            });
            let inputs = [0usize, 1].map(|i| {
                let p = &pools[i];
                PathQuote {
                    tokens: vec![
                        if zero { &p.token0 } else { &p.token1 }.clone(),
                        edges[i][0].to.clone(),
                    ],
                    edges: edges[i].to_vec(),
                    amount_in: total.clone(),
                    amount_out: quote_exact_in(p, &total, zero).unwrap().amount_out,
                }
            });
            let outputs = [0usize, 1].map(|i| {
                let p = &pools[i];
                let mut state = BTreeMap::from([(p.pool_id.clone(), p.clone())]);
                evaluate_path(&mut state, &edges[i], &total, funds).unwrap()
            });
            let until = Instant::now() + Duration::from_secs(30);
            let sell = crate::optimize_with_refinement_cutoff(
                &pools,
                inputs.as_slice(),
                &total,
                &Amount::zero(),
                limits,
                execution,
                until,
            )
            .unwrap();
            let buy = crate::exact_out::optimize_with_refinement_cutoff(
                &pools,
                &outputs,
                &total,
                &"21000000000".parse().unwrap(),
                limits,
                execution,
                until,
            )
            .unwrap();
            assert!(
                sell.evaluations <= limits.max_evaluations
                    && buy.evaluations <= limits.max_evaluations
            );
            for (quantity, selected) in [
                (Quantity::Input, sell.allocation.gross_buy_amount),
                (Quantity::Output, buy.allocation.required_input),
            ] {
                let plans = off_grid_proposals(
                    &pools,
                    edges.iter().map(|path| path.as_slice()).enumerate(),
                    &total,
                    limits,
                    quantity,
                    || true,
                );
                let first = &plans[0][0].1;
                assert!(first * 20u8 > &total.0 * 3u8 && first * 5u8 < total.0);
                let fallback = plans
                    .iter()
                    .find(|plan| &plan[0].1 * 2u8 > total.0)
                    .expect("retained reserve-bound proposal");
                let replay = |x: &BigUint| {
                    [x.clone(), &total.0 - x]
                        .into_iter()
                        .zip(&pools)
                        .map(|(amount, p)| match quantity {
                            Quantity::Input => {
                                quote_exact_in(p, &Amount(amount), zero)
                                    .unwrap()
                                    .amount_out
                                    .0
                            }
                            Quantity::Output => {
                                quote_exact_out(p, &Amount(amount), zero)
                                    .unwrap()
                                    .consumed_in
                                    .0
                            }
                        })
                        .sum::<BigUint>()
                };
                let active = replay(first);
                let old = replay(&fallback[0].1);
                let grid = (1..20u32).map(|part| replay(&(&total.0 * part / 20u8)));
                match quantity {
                    Quantity::Input => {
                        let best = grid
                            .chain(inputs.iter().map(|p| p.amount_out.0.clone()))
                            .max()
                            .unwrap();
                        eprintln!("ExactIn zero_for_one={zero} first={first} active={active} reserve={old} grid={best} selected={} evaluations={}", selected.0, sell.evaluations);
                        assert!(selected.0 >= active && active > old && active > best);
                    }
                    Quantity::Output => {
                        let best = grid
                            .chain(outputs.iter().map(|p| p.amount_in.0.clone()))
                            .min()
                            .unwrap();
                        eprintln!("ExactOut zero_for_one={zero} first={first} active={active} reserve={old} grid={best} selected={} evaluations={}", selected.0, buy.evaluations);
                        assert!(selected.0 <= active && active < old && active < best);
                    }
                }
            }
        }
    }

    #[test]
    fn fee_boundaries_improve_both_order_directions_in_the_first_pair_of_probes() {
        let pools = [pool(500), pool(3000)];
        let total: Amount = "3000000".parse().unwrap();
        let limits = OptimizationLimits {
            parts: 4,
            max_splits: 2,
            max_evaluations: 64,
        };
        for zero_for_one in [true, false] {
            let edges = pools.each_ref().map(|p| {
                [Edge {
                    orca_two_hop: false,
                    from_token: None,
                    protocol: p.protocol.clone(),
                    pool_id: p.pool_id.clone(),
                    zero_for_one,
                    to: if zero_for_one { &p.token1 } else { &p.token0 }.clone(),
                }]
            });
            for quantity in [Quantity::Input, Quantity::Output] {
                let proposals = off_grid_proposals(
                    &pools,
                    edges.iter().map(|path| path.as_slice()).enumerate(),
                    &total,
                    limits,
                    quantity,
                    || true,
                );
                let replay = |plan: &Vec<(usize, BigUint)>| {
                    assert_eq!(plan.len(), 2);
                    assert_eq!(plan.iter().map(|(_, n)| n).sum::<BigUint>(), total.0);
                    plan.iter()
                        .map(|(i, n)| {
                            let amount = Amount(n.clone());
                            match quantity {
                                Quantity::Input => {
                                    quote_exact_in(&pools[*i], &amount, zero_for_one)
                                        .unwrap()
                                        .amount_out
                                        .0
                                }
                                Quantity::Output => {
                                    quote_exact_out(&pools[*i], &amount, zero_for_one)
                                        .unwrap()
                                        .consumed_in
                                        .0
                                }
                            }
                        })
                        .sum::<BigUint>()
                };
                let center = replay(&proposals[0]);
                let improved = replay(&proposals[1]);
                match quantity {
                    Quantity::Input => {
                        assert!(improved > center);
                        assert_eq!(improved, BigUint::from(2_991_050u32));
                    }
                    Quantity::Output => {
                        assert!(improved < center);
                        assert_eq!(improved, BigUint::from(3_008_993u32));
                    }
                }
            }
        }
    }

    #[test]
    fn non_unit_price_uses_the_input_reserve_for_both_fee_grids() {
        // sqrt(price) = 2, so the virtual reserves are L/2 and 2L.
        // At 500 ppm each 2000 gross atoms puts 1999 into the curve.
        // Paying one input reserve releases exactly half the output reserve.
        let mut p = pool(500);
        let state = p.v3.as_mut().unwrap();
        state.sqrt_price_x96 = Amount(BigUint::from(2u8) << 96usize);
        let unit = BigUint::from(1u8) << 100usize;
        state.liquidity = Amount(&unit * 3998u32);
        for (zero_for_one, x_units, y_units) in [(true, 1u32, 4u32), (false, 4, 1)] {
            let leg = Leg::new(&p, zero_for_one).unwrap();
            let x = &unit * x_units * 1999u32;
            let y = &unit * y_units * 1999u32;
            let input = &unit * x_units * 2000u32;
            let output = &y / 2u8;
            assert_eq!(leg.gross(&input, Quantity::Input).unwrap(), output);
            assert_eq!(leg.gross(&output, Quantity::Output).unwrap(), input);
            assert!(leg.gross(&(&input - 1u8), Quantity::Input).unwrap() < output);
            assert!(leg.gross(&(&output + 1u8), Quantity::Output).unwrap() > input);
            assert_eq!(
                leg.endpoints(&(&input + 1u8), Quantity::Input).unwrap(),
                [input.clone(), input + 2000u32]
            );
            // The next fee step adds 1999 net atoms to the input reserve.
            let next = &y * (&x + 1999u32) / (&x * 2u8 + 1999u32);
            assert_eq!(
                leg.endpoints(&(&output + 1u8), Quantity::Output).unwrap(),
                [output, next]
            );
            assert!(leg.gross(&y, Quantity::Output).is_none());
        }
    }

    #[test]
    fn unsupported_fees_and_empty_liquidity_are_not_probed() {
        assert!(Leg::new(&pool(0), false).is_none());
        assert!(Leg::new(&pool(DENOMINATOR), true).is_none());
        let mut p = pool(500);
        p.v3.as_mut().unwrap().liquidity = Amount::zero();
        assert!(Leg::new(&p, true).is_none());
    }
}
