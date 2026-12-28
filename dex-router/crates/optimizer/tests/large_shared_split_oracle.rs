//! Independent large-order oracle for multi-hop split allocations.
//!
//! The arithmetic in this file owns the V2 invariant and independent V3 quote/state,
//! ordered shared-pool replay, and the reference grid. Production pricing is
//! used only to obtain an allocation. Shared references are feasible witnesses.

#[path = "large_shared_split_oracle/reference.rs"]
mod reference;

use num_bigint::BigUint;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};
use xone_domain::{
    protocols::V2State,
    v3::{V3BitmapWord, V3Tick},
    Amount, Pool, Snapshot,
};
use xone_optimizer::{
    exact_out, optimize_with_refinement_cutoff, OptimizationExecution, OptimizationLimits,
};
use xone_routing::{Budget, Edge, Graph, SearchExecution};

const A: &str = "0x0000000000000000000000000000000000000100";
const B: &str = "0x0000000000000000000000000000000000000101";
const C: &str = "0x0000000000000000000000000000000000000102";
const D: &str = "0x0000000000000000000000000000000000000103";
const PARTS: usize = 8;
const FEE_NUM: u128 = 997;
const FEE_DEN: u128 = 1000;
// Fixed-corpus quality line. Positive gaps above one ppm fail. Negative gaps
// mean production improved on the independent feasible reference. The fixed
// corpus observed a maximum positive gap of 0 ppm.
const MAX_REGRESSION_PPM: i128 = 1;

fn amount(n: u128) -> Amount {
    Amount(n.into())
}
fn units(n: &Amount) -> u128 {
    n.0.clone().try_into().unwrap()
}
fn case_total(seed: u64) -> u128 {
    let tier = [10u128.pow(18), 10u128.pow(21), 10u128.pow(24)][seed as usize % 3];
    tier * u128::from(1000 + seed % 2001) / 1000 + u128::from(seed % 1_000_003)
}
fn next_seed(seed: &mut u64) -> u64 {
    *seed = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *seed
}
fn ceil(n: BigUint, d: BigUint) -> u128 {
    ((n + &d - 1u8) / d).try_into().unwrap()
}
fn id_of(edge: &Edge, len: usize) -> usize {
    let id = usize::from_str_radix(edge.pool_id.trim_start_matches("0x"), 16).unwrap();
    assert!(
        id >= 0xa000 && id < 0xa000 + len,
        "unknown pool {}",
        edge.pool_id
    );
    id - 0xa000
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    SingleAndTwo,
    Disjoint,
    SharedFirst,
    SharedSecond,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    V2,
    V3,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct V2 {
    x: u128,
    y: u128,
}
impl V2 {
    fn out(self, input: u128) -> u128 {
        (BigUint::from(input) * self.y * FEE_NUM
            / (BigUint::from(self.x) * FEE_DEN + BigUint::from(input) * FEE_NUM))
            .try_into()
            .unwrap()
    }
    fn input(self, output: u128) -> u128 {
        assert!(output < self.y);
        ceil(
            BigUint::from(output) * self.x * FEE_DEN,
            BigUint::from(self.y - output) * FEE_NUM,
        )
    }
}
#[derive(Clone, Copy, Debug)]
struct Row {
    from: &'static str,
    to: &'static str,
    kind: Kind,
    v2: V2,
    v3: Option<reference::Route>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct V3ReplayState {
    sqrt_price_x96: u128,
    tick: i32,
    liquidity: u128,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct State {
    v2: V2,
    v3: Option<V3ReplayState>,
}

fn initial_states(rows: &[Row]) -> Vec<State> {
    rows.iter()
        .map(|row| State {
            v2: row.v2,
            v3: row.v3.map(|route| {
                let reference::Route {
                    start,
                    wide,
                    narrow,
                    ..
                } = route;
                V3ReplayState {
                    sqrt_price_x96: start,
                    tick: 0,
                    liquidity: wide + narrow,
                }
            }),
        })
        .collect()
}

#[derive(Debug, Default)]
struct RunStats {
    routes: usize,
    shares_pool: bool,
    disjoint_pair: bool,
    refined_strictly: bool,
    crossed_v3: bool,
    gap_ppm: Option<i128>,
}

fn path_sets(paths: &[Vec<Edge>]) -> Vec<BTreeSet<String>> {
    paths
        .iter()
        .map(|path| path.iter().map(|edge| edge.pool_id.clone()).collect())
        .collect()
}

fn has_shared_pool(paths: &[Vec<Edge>]) -> bool {
    let sets = path_sets(paths);
    sets.iter().enumerate().any(|(i, left)| {
        sets.iter()
            .skip(i + 1)
            .any(|right| left.iter().any(|pool| right.contains(pool)))
    })
}

fn assert_no_shared_v3(rows: &[Row], paths: &[Vec<Edge>]) {
    // V3 pools are deliberately excluded from shared allocations in this
    // fixture. If that changes, quote_state must accept the already-updated
    // V3 state before pricing the next route.
    for (left_index, left) in paths.iter().enumerate() {
        for right in paths.iter().skip(left_index + 1) {
            for edge in left {
                if rows[id_of(edge, rows.len())].kind == Kind::V3
                    && right.iter().any(|other| other.pool_id == edge.pool_id)
                {
                    panic!("V3 pool {} was allocated to multiple routes", edge.pool_id);
                }
            }
        }
    }
}

fn has_disjoint_two_hops(paths: &[Vec<Edge>]) -> bool {
    let sets = path_sets(paths);
    sets.iter().any(|set| {
        set.contains("0x000000000000000000000000000000000000a000")
            && set.contains("0x000000000000000000000000000000000000a001")
    }) && sets.iter().any(|set| {
        set.contains("0x000000000000000000000000000000000000a002")
            && set.contains("0x000000000000000000000000000000000000a003")
    })
}

fn decimals(token: &str, six: bool) -> u128 {
    if six && matches!(token, B | D) {
        1_000_000
    } else {
        1_000_000_000_000_000_000
    }
}
fn rows(
    shape: Shape,
    seed: u64,
    v3: bool,
    six: bool,
    total: u128,
    out_direction: bool,
) -> Vec<Row> {
    let human = total / 1_000_000_000_000_000_000 + 1;
    let cap = |token: &str| {
        human
            .saturating_mul(12)
            .saturating_mul(decimals(token, six))
    };
    let make = |from: &'static str, to: &'static str, rate_num: u128| Row {
        from,
        to,
        kind: Kind::V2,
        v2: V2 {
            x: cap(from),
            y: cap(to).saturating_mul(rate_num) / 1000,
        },
        v3: None,
    };
    let make_depth = |from: &'static str, to: &'static str, rate_num: u128, depth_pct: u128| {
        let mut row = make(from, to, rate_num);
        row.v2.x = row.v2.x * depth_pct / 100;
        row.v2.y = row.v2.y * depth_pct / 100;
        row
    };
    let mut out = match shape {
        Shape::SingleAndTwo => vec![
            make_depth(A, C, 500, 30),
            make(A, B, 1000),
            make(B, C, 1000),
        ],
        Shape::Disjoint => vec![
            make_depth(A, B, 1000, 100),
            make_depth(B, C, 1000, 101),
            make_depth(A, D, 1000, 99),
            make_depth(D, C, 1000, 100),
        ],
        Shape::SharedFirst => vec![
            make_depth(A, B, 1000, 100),
            make_depth(B, C, 1000, 101),
            make_depth(B, D, 1000, 99),
            make_depth(D, C, 1000, 100),
        ],
        Shape::SharedSecond => vec![
            make_depth(A, B, 1000, 100),
            make_depth(A, B, 1000, 101),
            make_depth(B, C, 1000, 99),
        ],
    };
    let mut random = seed ^ 0x9e37_79b9_7f4a_7c15;
    for row in &mut out {
        let depth_pct = 30 + next_seed(&mut random) % 271;
        let price_pct = 950 + next_seed(&mut random) % 101;
        row.v2.x = row.v2.x * u128::from(depth_pct) / 100;
        row.v2.y = row.v2.y * u128::from(depth_pct) * u128::from(price_pct) / 100_000;
    }
    if v3 {
        let direct = match shape {
            Shape::SharedFirst => 2,
            Shape::SharedSecond | Shape::Disjoint => 0,
            Shape::SingleAndTwo => out
                .iter()
                .position(|r| r.from == A && r.to == C)
                .expect("single-and-two must have a direct leg"),
        };
        // The V3 pool uses seed-derived depth. Its tick anchor stays at zero
        // so the independent Q96 formula and supporting-line bound share the
        // same exact initial price.
        let liquidity = out[direct].v2.x.saturating_mul(4);
        let start = reference::price(0);
        out[direct].kind = Kind::V3;
        out[direct].v3 = Some(reference::Route {
            start,
            tick: reference::price(if out_direction { 60 } else { -60 }),
            end: reference::price(if out_direction { 9000 } else { -9000 }),
            wide: liquidity * 2 / 3,
            narrow: liquidity / 3,
        });
    }
    out
}

fn route_tick_is_up(route: reference::Route) -> bool {
    let reference::Route { start, tick, .. } = route;
    tick > start
}

fn pools(rows: &[Row]) -> Vec<Pool> {
    let base: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let v3_template: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    rows.iter()
        .enumerate()
        .map(|(i, r)| {
            let mut p = if r.kind == Kind::V3 {
                v3_template.clone()
            } else {
                base.pools[0].clone()
            };
            p.pool_id = format!("0x{:040x}", 0xa000 + i);
            p.token0 = r.from.into();
            p.token1 = r.to.into();
            match r.kind {
                Kind::V2 => {
                    p.reserve0 = amount(r.v2.x);
                    p.reserve1 = amount(r.v2.y);
                    p.v2 = Some(V2State {
                        swap: None,
                        factory: format!("0x{:040x}", 0x7000),
                        code_sha256: "aa".repeat(32),
                    });
                }
                Kind::V3 => {
                    let s = p.v3.as_mut().unwrap();
                    let route = r.v3.unwrap();
                    let reference::Route {
                        start,
                        wide,
                        narrow,
                        ..
                    } = route;
                    s.tick = 0;
                    s.sqrt_price_x96 = amount(start);
                    s.liquidity = amount(wide + narrow);
                    let up = route_tick_is_up(route);
                    let current: i32 = 0;
                    let initialized = if up {
                        [current + 60, current + 9000]
                    } else {
                        [current - 9000, current - 60]
                    };
                    let mut words = [-1i32, 0i32]
                        .into_iter()
                        .map(|word_pos| V3BitmapWord {
                            word_pos,
                            bitmap: amount(0),
                        })
                        .collect::<Vec<_>>();
                    for tick in initialized {
                        let compressed = tick / 60;
                        let word = compressed.div_euclid(256);
                        let bit = compressed.rem_euclid(256) as u64;
                        let index = words
                            .iter()
                            .position(|entry| entry.word_pos == word)
                            .expect("fixture tick must stay in adjacent bitmap words");
                        words[index].bitmap.0.set_bit(bit, true);
                    }
                    s.tick_words = words;
                    s.ticks = vec![
                        V3Tick {
                            tick: initialized[0],
                            liquidity_gross: amount(if up { narrow } else { wide }),
                            liquidity_net: if up {
                                format!("-{}", narrow)
                            } else {
                                wide.to_string()
                            },
                        },
                        V3Tick {
                            tick: initialized[1],
                            liquidity_gross: amount(if up { wide } else { narrow }),
                            liquidity_net: if up {
                                format!("-{}", wide)
                            } else {
                                narrow.to_string()
                            },
                        },
                    ];
                }
            }
            p
        })
        .collect()
}

fn forward(row: Row, edge: &Edge) -> bool {
    edge.zero_for_one == (edge.from_token.as_deref().unwrap_or(row.from) == row.from)
}
fn apply_in(state: &mut [State], rows: &[Row], edges: &[Edge], input: u128) -> (u128, Vec<u128>) {
    let mut q = input;
    let mut trace = vec![input];
    for edge in edges {
        let id = id_of(edge, rows.len());
        let row = rows[id];
        if row.kind == Kind::V3 {
            let route = row.v3.unwrap();
            let (out_amount, crossed, sqrt_price_x96, tick, liquidity) =
                route.quote_state(false, q);
            q = out_amount;
            state[id].v3 = Some(V3ReplayState {
                sqrt_price_x96,
                tick,
                liquidity,
            });
            assert_eq!(
                crossed,
                tick != 0,
                "independent V3 crossing/state mismatch tick={tick} route={route:?}"
            );
            trace.push(q);
            continue;
        }
        let before = state[id].v2;
        let f = forward(row, edge);
        let (x, y) = if f {
            (before.x, before.y)
        } else {
            (before.y, before.x)
        };
        let out = V2 { x, y }.out(q);
        state[id].v2 = if f {
            V2 {
                x: x + q,
                y: y - out,
            }
        } else {
            V2 {
                x: y - out,
                y: x + q,
            }
        };
        q = out;
        trace.push(q);
    }
    (q, trace)
}
fn apply_out(state: &mut [State], rows: &[Row], edges: &[Edge], output: u128) -> (u128, Vec<u128>) {
    // First derive every required input from the final hop backwards without
    // touching pool state. This keeps the calculation independent of the
    // later execution order.
    let mut trace = vec![output; edges.len() + 1];
    let mut q = output;
    for (i, edge) in edges.iter().enumerate().rev() {
        let id = id_of(edge, rows.len());
        let row = rows[id];
        if row.kind == Kind::V3 {
            q = row.v3.unwrap().quote_state(true, q).0;
            trace[i] = q;
            continue;
        }
        let before = state[id].v2;
        let f = forward(row, edge);
        let (x, y) = if f {
            (before.x, before.y)
        } else {
            (before.y, before.x)
        };
        let input = V2 { x, y }.input(q);
        trace[i] = input;
        q = input;
    }
    let input = q;

    // Now replay in physical execution order, updating each shared pool only
    // after its own input/output pair is known. V3 state is updated from the
    // same independent cross-tick formula used during back-solving.
    let mut forward_q = input;
    for (i, edge) in edges.iter().enumerate() {
        let id = id_of(edge, rows.len());
        let row = rows[id];
        if row.kind == Kind::V3 {
            let route = row.v3.unwrap();
            let (quoted_input, crossed, sqrt_price_x96, tick, liquidity) =
                route.quote_state(true, trace[i + 1]);
            assert_eq!(
                quoted_input, trace[i],
                "ExactOut V3 reverse/forward input mismatch"
            );
            state[id].v3 = Some(V3ReplayState {
                sqrt_price_x96,
                tick,
                liquidity,
            });
            assert_eq!(crossed, tick != 0, "independent V3 crossing/state mismatch");
            forward_q = trace[i + 1];
            continue;
        }
        let before = state[id].v2;
        let f = forward(row, edge);
        let (x, y) = if f {
            (before.x, before.y)
        } else {
            (before.y, before.x)
        };
        let expected_out = trace[i + 1];
        assert!(
            expected_out < y,
            "ExactOut forward replay would drain a V2 pool"
        );
        state[id].v2 = if f {
            V2 {
                x: x + forward_q,
                y: y - expected_out,
            }
        } else {
            V2 {
                x: y - expected_out,
                y: x + forward_q,
            }
        };
        forward_q = expected_out;
    }
    assert_eq!(forward_q, output, "ExactOut forward replay output mismatch");
    (input, trace)
}

fn path_crossed_in(rows: &[Row], edges: &[Edge], input: u128) -> bool {
    let mut state = initial_states(rows);
    let mut q = input;
    for edge in edges {
        let id = id_of(edge, rows.len());
        if rows[id].kind == Kind::V3 {
            return rows[id].v3.unwrap().quote_state(false, q).1;
        }
        q = apply_in(&mut state, rows, std::slice::from_ref(edge), q).0;
    }
    false
}

fn path_crossed_out(rows: &[Row], edges: &[Edge], output: u128) -> bool {
    let mut state = initial_states(rows);
    let mut q = output;
    for edge in edges.iter().rev() {
        let id = id_of(edge, rows.len());
        if rows[id].kind == Kind::V3 {
            return rows[id].v3.unwrap().quote_state(true, q).1;
        }
        q = apply_out(&mut state, rows, std::slice::from_ref(edge), q).0;
    }
    false
}

fn assert_replayed_pool_states(rows: &[Row], state: &[State]) {
    // Allocation exposes production per-hop atoms, rather than mutable pool
    // snapshots. The state below is therefore reconstructed independently
    // from those atoms, and every V2 reserve plus V3 price/tick/liquidity
    // field is checked from the independent per-leg trace.
    assert_eq!(rows.len(), state.len());
    for (index, (row, after)) in rows.iter().zip(state).enumerate() {
        assert!(
            after.v2.x > 0 && after.v2.y > 0,
            "pool {index} has invalid V2 state"
        );
        if let Some(route) = row.v3 {
            let actual = after.v3.expect("V3 state was not replayed");
            let reference::Route {
                start,
                end,
                wide,
                narrow,
                ..
            } = route;
            assert!(
                actual.sqrt_price_x96 >= start.min(end) && actual.sqrt_price_x96 <= start.max(end),
                "V3 pool {index} final price left its initialized range"
            );
            assert_eq!(
                actual.liquidity,
                if actual.tick == 0 {
                    wide + narrow
                } else {
                    wide
                },
                "V3 pool {index} liquidity-net transition mismatch"
            );
        }
    }
}

fn replay_in(
    rows: &[Row],
    routes: &[xone_optimizer::AllocatedRoute],
    production_traces: &[xone_routing::ExactInAmountTrace],
) -> (u128, u128, usize, Vec<State>) {
    let mut state = initial_states(rows);
    if production_traces.is_empty() {
        assert_eq!(routes.len(), 1, "missing production leg trace");
        assert_eq!(
            routes[0].path.edges.len(),
            1,
            "missing multi-hop production trace"
        );
    } else {
        assert_eq!(
            routes.len(),
            production_traces.len(),
            "missing production leg trace"
        );
    }
    let mut input_total = 0;
    let mut output_total = 0;
    let mut multi = 0;
    for (route_index, route) in routes.iter().enumerate() {
        let input = units(&route.amount_in);
        input_total += input;
        let (output, trace) = apply_in(&mut state, rows, &route.path.edges, input);
        let independent = trace.iter().copied().map(amount).collect::<Vec<_>>();
        if let Some(production) = production_traces.get(route_index) {
            assert_eq!(
                independent, production.amounts,
                "ExactIn per-hop trace mismatch route={route_index} independent={independent:?} production={:?}",
                production.amounts
            );
        } else {
            assert_eq!(
                independent,
                [route.amount_in.clone(), route.amount_out.clone()],
                "single-hop ExactIn amount mismatch"
            );
        }
        assert_eq!(
            output,
            units(&route.amount_out),
            "ExactIn per-leg mismatch trace={trace:?}"
        );
        output_total += output;
        multi += 1;
    }
    assert!(
        state.iter().all(|s| s.v2.x > 0 && s.v2.y > 0),
        "replayed V2 pool state must remain positive"
    );
    assert_replayed_pool_states(rows, &state);
    (input_total, output_total, multi, state)
}
fn replay_out(
    rows: &[Row],
    routes: &[xone_routing::exact_out::ExactOutPathQuote],
) -> (u128, u128, usize, Vec<State>) {
    let mut state = initial_states(rows);
    let mut input_total = 0;
    let mut output_total = 0;
    let mut multi = 0;
    for (route_index, route) in routes.iter().enumerate() {
        let output = units(&route.amount_out);
        let (input, trace) = apply_out(&mut state, rows, &route.edges, output);
        let independent = trace.iter().copied().map(amount).collect::<Vec<_>>();
        assert_eq!(
            independent, route.amounts,
            "ExactOut per-hop trace mismatch route={route_index} independent={independent:?} production={:?}",
            route.amounts
        );
        assert_eq!(
            input,
            units(&route.amount_in),
            "ExactOut per-leg mismatch trace={trace:?} amounts={:?} edges={:?}",
            route.amounts,
            route.edges
        );
        input_total += input;
        output_total += output;
        multi += 1;
    }
    assert!(
        state.iter().all(|s| s.v2.x > 0 && s.v2.y > 0),
        "replayed ExactOut V2 pool state must remain positive"
    );
    assert_replayed_pool_states(rows, &state);
    (input_total, output_total, multi, state)
}

fn evaluate_split(
    rows: &[Row],
    paths: &[Vec<Edge>],
    amounts: [u128; 2],
    order: [usize; 2],
    out: bool,
) -> u128 {
    let mut state = initial_states(rows);
    let mut value = 0;
    for &which in &order {
        value += if out {
            apply_out(&mut state, rows, &paths[which], amounts[which]).0
        } else {
            apply_in(&mut state, rows, &paths[which], amounts[which]).0
        };
    }
    value
}
fn candidate_grid(rows: &[Row], paths: &[Vec<Edge>], total: u128, out: bool) -> u128 {
    if paths.len() == 1 {
        let mut state = initial_states(rows);
        return if out {
            apply_out(&mut state, rows, &paths[0], total).0
        } else {
            apply_in(&mut state, rows, &paths[0], total).0
        };
    }
    let mut best: Option<u128> = None;
    for i in 1..PARTS {
        let amounts = [
            total * i as u128 / PARTS as u128,
            total - total * i as u128 / PARTS as u128,
        ];
        for left in 0..paths.len() {
            for right in 0..paths.len() {
                if left == right {
                    continue;
                }
                for order in [[0usize, 1], [1, 0]] {
                    let selected = [&paths[left], &paths[right]];
                    let selected_paths = selected.iter().map(|p| (*p).clone()).collect::<Vec<_>>();
                    let value = evaluate_split(rows, &selected_paths, amounts, order, out);
                    best =
                        Some(best.map_or(value, |b| if out { b.min(value) } else { b.max(value) }));
                }
            }
        }
    }
    best.expect("at least two candidate paths")
}
fn dense_candidate_reference(
    rows: &[Row],
    paths: &[Vec<Edge>],
    total: u128,
    out: bool,
) -> (u128, bool) {
    if paths.len() == 1 {
        return (candidate_grid(rows, paths, total, out), false);
    }
    let grid = candidate_grid(rows, paths, total, out);
    let mut best = grid;
    let mut strictly_better = false;
    let better = |a: u128, b: u128| if out { a < b } else { a > b };
    for center in 1..PARTS {
        for left in 0..paths.len() {
            for right in 0..paths.len() {
                if left == right {
                    continue;
                }
                let selected = vec![paths[left].clone(), paths[right].clone()];
                for order in [[0usize, 1], [1, 0]] {
                    let mut first =
                        (total * center as u128 / PARTS as u128).clamp(1, total.saturating_sub(1));
                    let mut value =
                        evaluate_split(rows, &selected, [first, total - first], order, out);
                    // Start at every 1/8-grid interior point, then search
                    // progressively finer neighborhoods. The final step is
                    // at most one millionth of the order, independent of
                    // the production optimizer's refinement schedule.
                    for denominator in [64u128, 512, 4_096, 32_768, 262_144, 1_000_000] {
                        let step = (total / denominator).max(1);
                        loop {
                            let mut candidate = None;
                            for delta in [-(step as i128), step as i128] {
                                let probe = first
                                    .saturating_add_signed(delta)
                                    .clamp(1, total.saturating_sub(1));
                                if probe == first {
                                    continue;
                                }
                                let probe_value = evaluate_split(
                                    rows,
                                    &selected,
                                    [probe, total - probe],
                                    order,
                                    out,
                                );
                                if better(probe_value, value) {
                                    candidate = Some((probe, probe_value));
                                }
                            }
                            if let Some((probe, probe_value)) = candidate {
                                first = probe;
                                value = probe_value;
                            } else {
                                break;
                            }
                        }
                    }
                    if better(value, grid) {
                        strictly_better = true;
                    }
                    if better(value, best) {
                        best = value;
                    }
                }
            }
        }
    }
    assert!(!better(grid, best), "refinement regressed relative to grid");
    (best, strictly_better)
}
fn linear_convex_bound(rows: &[Row], paths: &[Vec<Edge>], total: u128, out: bool) -> u128 {
    // This is the supporting line at each configured start price. Ignoring
    // fees and curvature gives a legal upper bound for ExactIn and the
    // corresponding lower bound for ExactOut. V3 contributes start^2/Q96^2.
    let mut best_num = BigUint::from(0u8);
    let mut best_den = BigUint::from(1u8);
    for path in paths {
        let mut num = BigUint::from(1u8);
        let mut den = BigUint::from(1u8);
        for edge in path {
            let row = rows[id_of(edge, rows.len())];
            if let Some(reference::Route { start, .. }) = row.v3 {
                let q96 = BigUint::from(1u128 << 96);
                num *= BigUint::from(start) * start;
                den *= &q96 * &q96;
                continue;
            }
            let f = forward(row, edge);
            let (n, d) = if f {
                (row.v2.y, row.v2.x)
            } else {
                (row.v2.x, row.v2.y)
            };
            num *= n;
            den *= d;
        }
        if num.clone() * &best_den > best_num.clone() * &den {
            best_num = num;
            best_den = den;
        }
    }
    if out {
        ceil(BigUint::from(total) * best_den, best_num)
    } else {
        (BigUint::from(total) * best_num / best_den)
            .try_into()
            .unwrap()
    }
}
fn ppm(out: bool, actual: u128, reference: u128) -> i128 {
    let d = actual.abs_diff(reference) as i128 * 1_000_000 / reference as i128;
    let production_better = if out {
        actual < reference
    } else {
        actual > reference
    };
    if production_better {
        -d
    } else {
        d
    }
}

fn run(shape: Shape, out: bool, v3: bool, six: bool, seed: u64, limited: bool) -> RunStats {
    let total = case_total(seed);
    let rows = rows(shape, seed, v3, six, total, out);
    let ps = pools(&rows);
    let graph = Graph::build(&ps).unwrap_or_else(|err| {
        panic!(
            "graph build failed shape={shape:?} out={out} v3={v3} six={six} seed={seed}: {err:?}"
        )
    });
    let budget = Budget {
        split_parts: PARTS,
        max_hops: 3,
        max_candidates: 32,
        max_expansions: 2048,
    };
    let limits = OptimizationLimits {
        parts: PARTS,
        max_splits: 2,
        max_evaluations: if limited { 1 } else { 1024 },
    };
    let cutoff = Instant::now() + Duration::from_secs(120);
    let refinement = xone_routing::SplitRefinement {
        cutoff,
        max_splits: 2,
    };
    let mut refined_strictly = false;
    let mut observed_gap_ppm = None;
    if out {
        let search_output = amount(total);
        let paths = xone_routing::exact_out::search(
            &graph,
            &ps,
            C,
            A,
            &search_output,
            budget,
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
        )
        .unwrap();
        assert!(
            !paths.candidates.is_empty(),
            "no ExactOut candidates shape={shape:?} seed={seed} total={total} six={six} v3={v3} excluded={:?} expansions={} budget_exhausted={}"
            , paths.excluded_pools, paths.expansions, paths.budget_exhausted
        );
        let r = exact_out::optimize_with_refinement_cutoff(
            &ps,
            &paths.candidates,
            &amount(total),
            &amount(total * 10_000),
            limits,
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            cutoff,
        )
        .unwrap();
        if limited {
            assert!(
                r.budget_exhausted,
                "limited ExactOut must be marked exhausted"
            );
        } else {
            assert!(r.grid_exhaustive);
        }
        let a = r.allocation;
        assert_eq!(units(&a.target_output), total);
        let (input, output, multi, _state) = replay_out(&rows, &a.routes);
        assert_eq!(input, units(&a.required_input));
        assert_eq!(output, total);
        if !limited {
            let candidate_edges = paths
                .candidates
                .iter()
                .map(|p| p.edges.clone())
                .collect::<Vec<_>>();
            let grid = candidate_grid(&rows, &candidate_edges, total, true);
            let (witness, refined) =
                dense_candidate_reference(&rows, &candidate_edges, total, true);
            refined_strictly = refined;
            let linear_lower = linear_convex_bound(&rows, &candidate_edges, total, true);
            assert!(input <= grid, "ExactOut worse than complete 8-part grid input={input} grid={grid} shape={shape:?} v3={v3}");
            assert!(input >= linear_lower, "ExactOut crossed convex lower bound");
            let gap = ppm(true, input, witness);
            observed_gap_ppm = Some(gap);
            assert!(
                gap <= MAX_REGRESSION_PPM,
                "ExactOut ppm regression {gap} > {MAX_REGRESSION_PPM}"
            );
            println!(
                "shape={shape:?} out=true v3={v3} six={six} seed={seed} gap_ppm={}",
                gap
            );
        }
        let paths = a
            .routes
            .iter()
            .map(|route| route.edges.clone())
            .collect::<Vec<_>>();
        assert_no_shared_v3(&rows, &paths);
        RunStats {
            routes: multi,
            shares_pool: has_shared_pool(&paths),
            disjoint_pair: has_disjoint_two_hops(&paths),
            refined_strictly,
            crossed_v3: a
                .routes
                .iter()
                .any(|route| path_crossed_out(&rows, &route.edges, units(&route.amount_out))),
            gap_ppm: observed_gap_ppm,
        }
    } else {
        let paths = xone_routing::search_with_refinement_cutoff(
            &graph,
            &ps,
            (A, C),
            &amount(total),
            budget,
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
            refinement,
        )
        .unwrap();
        assert!(!paths.candidates.is_empty());
        let r = optimize_with_refinement_cutoff(
            &ps,
            &paths.candidates,
            &amount(total),
            &Amount::zero(),
            limits,
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            cutoff,
        )
        .unwrap();
        if limited {
            assert!(r.budget_exhausted);
        } else {
            assert!(r.grid_exhaustive);
        }
        let a = r.allocation;
        assert_eq!(units(&a.sell_amount), total);
        assert_eq!(units(&a.refund), 0);
        let (input, output, multi, _state) = replay_in(&rows, &a.routes, &a.route_amounts);
        assert_eq!(input, total);
        assert_eq!(output, units(&a.gross_buy_amount));
        if !limited {
            let candidate_edges = paths
                .candidates
                .iter()
                .map(|p| p.edges.clone())
                .collect::<Vec<_>>();
            let grid = candidate_grid(&rows, &candidate_edges, total, false);
            let (witness, refined) =
                dense_candidate_reference(&rows, &candidate_edges, total, false);
            refined_strictly = refined;
            let linear_upper = linear_convex_bound(&rows, &candidate_edges, total, false);
            assert!(output >= grid, "ExactIn worse than complete 8-part grid");
            assert!(output <= linear_upper, "ExactIn crossed convex upper bound");
            let gap = ppm(false, output, witness);
            observed_gap_ppm = Some(gap);
            assert!(
                gap <= MAX_REGRESSION_PPM,
                "ExactIn ppm regression {gap} > {MAX_REGRESSION_PPM}"
            );
            println!(
                "shape={shape:?} out=false v3={v3} six={six} seed={seed} gap_ppm={}",
                gap
            );
        }
        let paths = a
            .routes
            .iter()
            .map(|route| route.path.edges.clone())
            .collect::<Vec<_>>();
        assert_no_shared_v3(&rows, &paths);
        RunStats {
            routes: multi,
            shares_pool: has_shared_pool(&paths),
            disjoint_pair: has_disjoint_two_hops(&paths),
            refined_strictly,
            crossed_v3: a
                .routes
                .iter()
                .any(|route| path_crossed_in(&rows, &route.path.edges, units(&route.amount_in))),
            gap_ppm: observed_gap_ppm,
        }
    }
}

#[test]
fn large_shared_split_oracle_matrix() {
    let shapes = [
        Shape::SingleAndTwo,
        Shape::Disjoint,
        Shape::SharedFirst,
        Shape::SharedSecond,
    ];
    let mut total_crossed = 0;
    let mut total_strict_refinements = 0;
    let mut max_positive_gap = 0;
    let mut min_negative_gap = 0;
    for shape in shapes {
        for out in [false, true] {
            let mut valid = 0;
            let mut multi = 0;
            let mut shared = 0;
            let mut disjoint_pair = 0;
            let mut crossed = 0;
            let mut strict_refinements = 0;
            let mut fingerprints = [BTreeSet::new(), BTreeSet::new()];
            let mut fingerprint_counts = [0usize, 0usize];
            for seed in 0..8u64 {
                let corpus_seed = 0x5eed_18d0 ^ seed;
                let v3 = seed % 2 == 0 && seed % 3 != 0;
                let six = seed % 3 == 0;
                let total = case_total(corpus_seed);
                let fingerprint = rows(shape, corpus_seed, v3, six, total, out)
                    .iter()
                    .map(|row| (row.v2.x, row.v2.y))
                    .collect::<Vec<_>>();
                let mode = usize::from(v3);
                fingerprint_counts[mode] += 1;
                assert!(
                    fingerprints[mode].insert(fingerprint),
                    "duplicate pool state shape={shape:?} out={out} v3={v3} seed={corpus_seed}"
                );
                let stats = run(shape, out, v3, six, corpus_seed, false);
                multi += usize::from(stats.routes >= 2);
                shared += usize::from(stats.shares_pool);
                disjoint_pair += usize::from(stats.disjoint_pair);
                crossed += usize::from(stats.crossed_v3);
                strict_refinements += usize::from(stats.refined_strictly);
                if let Some(gap) = stats.gap_ppm {
                    max_positive_gap = max_positive_gap.max(gap);
                    min_negative_gap = min_negative_gap.min(gap);
                }
                valid += 1;
            }
            assert_eq!(valid, 8);
            assert_eq!(fingerprints[0].len(), fingerprint_counts[0]);
            assert_eq!(fingerprints[1].len(), fingerprint_counts[1]);
            let minimum = if matches!(
                shape,
                Shape::SharedFirst | Shape::SharedSecond | Shape::Disjoint
            ) {
                4
            } else {
                0
            };
            assert!(multi >= minimum, "shape={shape:?} out={out} multi={multi}");
            if matches!(shape, Shape::SharedFirst | Shape::SharedSecond) {
                assert!(
                    shared >= 4,
                    "shape={shape:?} out={out} shared_routes={shared}"
                );
            }
            if shape == Shape::Disjoint {
                assert!(
                    disjoint_pair >= 4,
                    "shape={shape:?} out={out} disjoint_pairs={disjoint_pair}"
                );
            }
            if fingerprint_counts[1] > 0 {
                total_crossed += crossed;
            }
            total_strict_refinements += strict_refinements;
            if matches!(
                shape,
                Shape::Disjoint | Shape::SharedFirst | Shape::SharedSecond
            ) {
                // Reuse a corpus seed known to have a valid route. This run
                // intentionally uses one evaluation to exercise the budget
                // exhausted marker, rather than making route discovery part
                // of the budget assertion.
                let _ = run(shape, out, false, true, 0x5eed_18d0, true);
            }
        }
    }
    assert!(
        total_crossed > 0,
        "no selected trade crossed an initialized V3 tick"
    );
    assert!(
        total_strict_refinements >= 4,
        "fewer than four samples strictly improved on the complete grid: {total_strict_refinements}"
    );
    println!(
        "oracle ppm summary max_positive={} min_negative={} threshold={}",
        max_positive_gap, min_negative_gap, MAX_REGRESSION_PPM
    );
    println!(
        "oracle coverage crossed_v3={} strict_refinements={}",
        total_crossed, total_strict_refinements
    );
    assert!(max_positive_gap <= MAX_REGRESSION_PPM);
}
