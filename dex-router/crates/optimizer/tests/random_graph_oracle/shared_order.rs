//! A/X, A/Y, X/Y, X/D, Y/D. The two three-hop paths trade the same
//! physical pool in opposite directions. Pool IDs never depend on array order.
use super::*;
use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};
use xone_optimizer::exact_out;

const TOTAL: u128 = 8;
const LIMIT: usize = 10_000;
const IN: [(u64, u64); 5] = [(1, 14), (13, 16), (1, 13), (16, 10), (14, 20)];
const OUT: [(u64, u64); 5] = [(14, 5), (15, 11), (1, 19), (8, 17), (9, 10)];

fn diamond(reserves: [(u64, u64); 5]) -> SimGraph {
    let mut g = SimGraph {
        pools: [SimPool { a: 0, b: 0, ra: 0, rb: 0 }; MAX_POOLS],
        len: 0,
    };
    for ((a, b), (x, y)) in [(0, 2), (0, 3), (2, 3), (2, 1), (3, 1)].into_iter().zip(reserves) {
        g.add(a, b, x, y);
    }
    g
}

fn pools(g: SimGraph) -> Vec<Pool> {
    g.pools[..g.len].iter().enumerate()
        .map(|(i, p)| pool(i, p.a, p.b, p.ra, p.rb)).collect()
}

// A leg contains each physical pair at most once. Inverting its hops in
// reverse order therefore produces exactly the forward settlement state.
fn trade(g: &mut SimGraph, leg: Leg, size: u128, out: bool) -> Option<Trace> {
    let mut trace = [size; 4];
    let n = leg.len as usize;
    for k in 0..n {
        let i = if out { n - 1 - k } else { k };
        let (x, y) = g.reserves(leg.hops[i]);
        let (x, y) = (BigUint::from(x), BigUint::from(y));
        if out {
            let wanted = BigUint::from(trace[i + 1]);
            if wanted >= y {
                return None;
            }
            trace[i] = (x * &wanted * 1000u32 / ((y - wanted) * 997u32) + 1u32)
                .to_u128().unwrap();
        } else {
            let net = BigUint::from(trace[i]) * 997u32;
            let got = (y * &net) / (x * 1000u32 + net);
            if got.is_zero() {
                return None;
            }
            trace[i + 1] = got.to_u128().unwrap();
        }
        g.swap(leg.hops[i], trace[i], trace[i + 1]);
    }
    Some(trace)
}

#[derive(Debug)]
struct Optima {
    best: Option<u128>,
    standalone_only: Option<u128>,
    deferred_possible: bool,
}

fn solve(g: SimGraph, paths: &[Leg], out: bool) -> Optima {
    let viable: Vec<_> = paths.iter().map(|&p| {
        (1..=TOTAL).any(|size| trade(&mut { g }, p, size, out).is_some())
    }).collect();
    // Only the two three-hop paths can share a reversed pair. One must
    // already be viable, and the other must at least reach the shared pair
    // in quote order. Its last quote may still fail after crossing the pair.
    let mut crossed = paths.iter().enumerate().filter(|(_, p)| p.len == 3);
    let deferred_possible = crossed.clone().any(|(i, _)| viable[i])
        && crossed.any(|(i, &p)| {
            let mut lead = p;
            lead.len = 1;
            lead.hops[0] = p.hops[if out { 2 } else { 0 }];
            !viable[i] && trade(&mut { g }, lead, if out { 1 } else { TOTAL }, out).is_some()
        });
    let mut result = Optima { best: None, standalone_only: None, deferred_possible };
    for_each_allocation(paths.len(), TOTAL, 2, |plan| {
        let mut state = g;
        let mut value = 0;
        for &(index, size) in plan {
            let Some(trace) = trade(&mut state, paths[index], size, out) else { return };
            value += trace[if out { 0 } else { paths[index].len as usize }];
        }
        let improve = |slot: &mut Option<u128>| {
            if slot.is_none_or(|v| if out { value < v } else { value > v }) {
                *slot = Some(value);
            }
        };
        improve(&mut result.best);
        if plan.iter().all(|&(index, _)| viable[index]) {
            improve(&mut result.standalone_only);
        }
    });
    result
}

fn budget(max_expansions: usize) -> Budget {
    Budget { max_hops: 3, max_candidates: 64, split_parts: TOTAL as usize, max_expansions }
}

fn limits(max_evaluations: usize) -> OptimizationLimits {
    OptimizationLimits { max_splits: 2, parts: TOTAL as usize, max_evaluations }
}

fn execution() -> OptimizationExecution<'static> {
    OptimizationExecution { budget: None, funds: None }
}

fn search_execution() -> SearchExecution<'static> {
    SearchExecution { max_pools_per_hop: None, control: None, funds: None }
}

fn permutations(g: SimGraph, mut check: impl FnMut(&[Pool], &Graph, Budget, SearchExecution<'static>)) {
    let original = pools(g);
    for mut rank in 0..120 {
        let bounded = rank == 119;
        let mut p = original.clone();
        for i in 0..5 {
            p.swap(i, i + rank % (5 - i));
            rank /= 5 - i;
        }
        let graph = Graph::build(&p).unwrap();
        let mut b = budget(LIMIT);
        let mut e = search_execution();
        if bounded {
            // There are exactly three independently quoteable paths.
            b.max_candidates = 3;
            e.max_pools_per_hop = Some(64);
        }
        check(&p, &graph, b, e);
    }
}

fn check_traces(g: SimGraph, first: &[Edge], second: &[Edge], expected: [Trace; 2], out: bool) {
    let canonical = pools(g);
    let legs = enumerate(g);
    let a = leg_of(first, &legs, &canonical);
    let b = leg_of(second, &legs, &canonical);
    assert_eq!(a.hops, [(0, true), (2, true), (4, true)]);
    assert_eq!(b.hops, [(1, true), (2, false), (3, true)]);
    let size = |i: usize| expected[i][if out { 3 } else { 0 }];
    let mut state = g;
    assert_eq!(trade(&mut state, a, size(0), out), Some(expected[0]));
    assert_eq!(trade(&mut state, b, size(1), out), Some(expected[1]));
    assert_eq!(trade(&mut { g }, b, size(1), out), None);

    // Replay the hand split explicitly, even when another split ties it.
    let start = || canonical.iter().cloned().map(|p| (p.pool_id.clone(), p)).collect();
    let replay = |state, edges: &[Edge], size| {
        if out {
            xone_routing::exact_out::evaluate_path_owned(state, edges, &amount(size), None)
                .map(|(quote, next)| (quote.amounts, next))
        } else {
            xone_routing::evaluate_path_owned_with_trace(state, edges, &amount(size), None)
                .map(|(trace, next)| (trace.amounts, next))
        }
    };
    let (amounts, state) = replay(start(), first, size(0)).unwrap();
    assert_trace(&amounts, expected[0], a, "first");
    let (amounts, _) = replay(state, second, size(1)).unwrap();
    assert_trace(&amounts, expected[1], b, "second");
    assert!(replay(start(), second, size(1)).is_err());
}

#[test]
fn reverse_shared_pool_exact_in() {
    let g = diamond(IN);
    let oracle = solve(g, &enumerate(g), false);
    assert_eq!(oracle.best, Some(11));
    assert_eq!(oracle.standalone_only, Some(10));
    permutations(g, |p, graph, budget, exec| {
        let search = xone_routing::search_bounded_with_funds(
            graph, p, SELL, BUY, &amount(TOTAL), budget, exec,
        ).unwrap();
        assert_eq!(search.candidates.len(), 3);
        assert_eq!(search.candidates.deferred().len(), 1);
        let result = optimize_with_limits(
            p, &search.candidates, &amount(TOTAL), &Amount::zero(), limits(LIMIT), execution(),
        ).unwrap();
        assert_eq!(result.allocation.gross_buy_amount, amount(11));
        let r = &result.allocation.routes;
        assert_eq!(r.len(), 2);
        check_traces(g, &r[0].path.edges, &r[1].path.edges, [[2, 9, 11, 8], [6, 5, 7, 3]], false);
    });
}

#[test]
fn reverse_shared_pool_exact_out() {
    let g = diamond(OUT);
    let oracle = solve(g, &enumerate(g), true);
    assert_eq!(oracle.best, Some(41));
    assert_eq!(oracle.standalone_only, Some(49));
    permutations(g, |p, graph, budget, exec| {
        let search = xone_routing::exact_out::search(
            graph, p, SELL, BUY, &amount(TOTAL), budget, exec,
        ).unwrap();
        assert_eq!(search.candidates.len(), 3);
        assert_eq!(search.candidates.deferred().len(), 1);
        let result = exact_out::optimize_with_limits(
            p, &search.candidates, &amount(TOTAL), &amount(u64::MAX.into()), limits(LIMIT), execution(),
        ).unwrap();
        assert_eq!(result.allocation.required_input, amount(41));
        let r = &result.allocation.routes;
        assert_eq!(r.len(), 2);
        check_traces(g, &r[0].edges, &r[1].edges, [[22, 3, 14, 6], [19, 6, 2, 2]], true);
    });
}

#[test]
fn deferred_pairs_respect_split_input_and_work_limits() {
    let input = pools(diamond(IN));
    let output = pools(diamond(OUT));
    let gi = Graph::build(&input).unwrap();
    let go = Graph::build(&output).unwrap();
    let total = amount(TOTAL);
    let forward = |n| xone_routing::search(&gi, &input, SELL, BUY, &total, budget(n));
    let reverse = |n| xone_routing::exact_out::search(
        &go, &output, SELL, BUY, &total, budget(n), search_execution(),
    );
    for n in [1, 2, 3, 6] {
        match forward(n) {
            Ok(s) => {
                assert!(s.expansions <= n && s.evaluations + s.prefix_evaluations <= n);
                assert!(s.budget_exhausted);
            }
            Err(error) => assert_eq!(error.0, "BUDGET_EXHAUSTED"),
        }
        match reverse(n) {
            Ok(s) => {
                assert!(s.expansions <= n && s.evaluations <= n);
                assert!(s.budget_exhausted);
            }
            Err(error) => assert_eq!(error.0, "BUDGET_EXHAUSTED"),
        }
    }
    let si = forward(LIMIT).unwrap();
    let so = reverse(LIMIT).unwrap();
    let sell = |l| optimize_with_limits(
        &input, &si.candidates, &total, &Amount::zero(), l, execution(),
    );
    let buy = |l, cap| exact_out::optimize_with_limits(
        &output, &so.candidates, &total, &amount(cap), l, execution(),
    );
    let single = OptimizationLimits { max_splits: 1, ..limits(LIMIT) };
    assert_eq!(sell(single).unwrap().allocation.gross_buy_amount, amount(8));
    assert_eq!(buy(single, 100).unwrap_err().0, "NO_ROUTE");
    assert_eq!(buy(limits(LIMIT), 40).unwrap_err().0, "EXACT_OUT_MAX_INPUT");
    assert_eq!(buy(limits(LIMIT), 41).unwrap().allocation.required_input, amount(41));
    // Include the boundary where all normal candidates fit but the seven
    // additional splits cannot all be replayed.
    for n in [1, 2, 3, 45, 46] {
        match sell(limits(n)) {
            Ok(r) => assert!(r.evaluations <= n && r.budget_exhausted && !r.grid_exhaustive),
            Err(error) => assert_eq!(error.0, "BUDGET_EXHAUSTED"),
        }
        match buy(limits(n), 100) {
            Ok(r) => assert!(r.evaluations <= n && r.budget_exhausted && !r.grid_exhaustive),
            Err(error) => assert_eq!(error.0, "BUDGET_EXHAUSTED"),
        }
    }
}

#[test]
fn failed_two_hop_label_can_finish_in_four_hops() {
    let b = Budget { max_hops: 4, ..budget(LIMIT) };
    let exec = || SearchExecution { max_pools_per_hop: Some(64), ..search_execution() };
    let total = amount(TOTAL);

    // A/Y/X/Z/D. Z/D maps 3 -> 3, retaining the original hand split.
    let mut g = diamond(IN);
    g.pools[3].b = 4;
    g.add(4, 1, 1_000, 1_008);
    let p = pools(g);
    let search = xone_routing::search_bounded_with_funds(
        &Graph::build(&p).unwrap(), &p, SELL, BUY, &total, b, exec(),
    ).unwrap();
    assert!(search.candidates.deferred().iter().any(|(_, path)| path.len() == 4));
    let result = optimize_with_limits(
        &p, &search.candidates, &total, &Amount::zero(), limits(LIMIT), execution(),
    ).unwrap();
    assert_eq!(result.allocation.gross_buy_amount, amount(11));

    // A/Z/Y/X/D. Buying 19 Z requires 19 A.
    let mut g = diamond(OUT);
    g.pools[1].a = 4;
    g.add(0, 4, 1_000, 1_024);
    let p = pools(g);
    let search = xone_routing::exact_out::search(
        &Graph::build(&p).unwrap(), &p, SELL, BUY, &total, b, exec(),
    ).unwrap();
    assert!(search.candidates.deferred().iter().any(|(_, path)| path.len() == 4));
    let result = exact_out::optimize_with_limits(
        &p, &search.candidates, &total, &amount(100), limits(LIMIT), execution(),
    ).unwrap();
    assert_eq!(result.allocation.required_input, amount(41));
}

#[test]
fn deferred_limits_do_not_take_normal_quote_slots() {
    // Add four A/X alternatives as potential predecessors of one failed path.
    let mut p = pools(diamond(IN));
    p.extend((5..9).map(|i| pool(i, 0, 2, 1, 14)));
    let search = xone_routing::search(
        &Graph::build(&p).unwrap(), &p, SELL, BUY, &amount(TOTAL), budget(LIMIT),
    ).unwrap();
    assert_eq!(search.candidates.len(), 11);
    assert_eq!(search.candidates.deferred().len(), 4);
    assert!(search.budget_exhausted && search.search_work_limit_hit);
    // Nine failed Y/X/D suffixes can be activated by the same A/X/Y/D path.
    let mut p = pools(diamond(OUT));
    p.extend((5..13).map(|i| pool(i, 2, 1, 8, 17)));
    let search = xone_routing::exact_out::search(
        &Graph::build(&p).unwrap(), &p, SELL, BUY, &amount(TOTAL), budget(LIMIT), search_execution(),
    ).unwrap();
    assert_eq!(search.candidates.len(), 11);
    assert_eq!(search.candidates.deferred().len(), 8);
    assert!(search.budget_exhausted && search.search_work_limit_hit);
}

#[test]
fn deferred_completion_respects_tight_pool_caps() {
    for cap in [1, 2] {
        let p = pools(diamond(IN));
        let search = xone_routing::search_bounded_with_funds(
            &Graph::build(&p).unwrap(), &p, SELL, BUY, &amount(TOTAL),
            budget(LIMIT),
            SearchExecution { max_pools_per_hop: Some(cap), control: None, funds: None },
        ).unwrap();
        assert!(search.expansions <= LIMIT);
        assert!(search.candidates.deferred().iter().all(|(_, path)| path.len() <= 3));
    }
}

fn initial_reverse_error(p: &[Pool]) -> String {
    let graph = Graph::build(p).unwrap();
    let edge = graph.edges_between(&p[2].token1, &p[2].token0).next().unwrap();
    let mut state = p.iter().cloned().map(|pool| (pool.pool_id.clone(), pool)).collect();
    xone_routing::evaluate_path(&mut state, std::slice::from_ref(edge), &amount(5)).unwrap_err().0
}

#[test]
fn inconsistent_balances_and_missing_predecessors_are_not_deferred() {
    let mut g = diamond(IN);
    g.pools[2].ra = 5;
    g.pools[2].rb = 7;
    let mut p = pools(g);
    p[2].v2.as_mut().unwrap().swap.as_mut().unwrap().raw_balance0 = amount(4);
    assert_eq!(initial_reverse_error(&p), "V2_SWAP_INVARIANT");
    let search = xone_routing::search(
        &Graph::build(&p).unwrap(), &p, SELL, BUY, &amount(TOTAL), budget(LIMIT),
    ).unwrap();
    // X/Y succeeds, but Y/X fails the adjusted balance invariant.
    assert!(search.candidates.iter().any(|q| q.edges.len() == 3));
    assert!(search.candidates.deferred().is_empty());
    let p = pools(diamond(OUT));
    let p = &p[1..]; // no A/X, hence no path can increase the X reserve of X/Y.
    let search = xone_routing::exact_out::search(
        &Graph::build(p).unwrap(), p, SELL, BUY, &amount(TOTAL), budget(LIMIT), search_execution(),
    ).unwrap();
    assert!(!search.candidates.is_empty());
    assert!(search.candidates.deferred().is_empty());
}

#[test]
fn zero_output_in_a_reserve_only_pool_reaches_cost_scoring() {
    let mut p = pools(diamond(IN));
    // The reserve-only kernel signals INSUFFICIENT_OUTPUT instead of
    // V2_SWAP_OUTPUT_REQUIRED on the initially unquoteable Y/X hop.
    p[2].protocol = "uniswap-v2".into();
    p[2].adapter_version = "uniswap-v2/1".into();
    p[2].v2 = None;
    assert_eq!(initial_reverse_error(&p), "INSUFFICIENT_OUTPUT");
    let search = xone_routing::search(
        &Graph::build(&p).unwrap(), &p, SELL, BUY, &amount(TOTAL), budget(LIMIT),
    ).unwrap();
    assert_eq!(search.candidates.deferred().len(), 1);
    let mut scored = false;
    let selected = xone_optimizer::optimize_with_costs(
        &p, &search.candidates, &amount(TOTAL), limits(LIMIT), execution(),
        &mut |allocation| {
            scored |= allocation.gross_buy_amount == amount(11);
            Ok(Some(Amount::zero()))
        },
    ).unwrap();
    assert!(scored);
    assert_eq!(selected.optimization.allocation.gross_buy_amount, amount(11));
}

// Each seed has its own stream and fixed stratum. Only the independent oracle
// decides which sample qualifies. Neither production nor another seed can
// affect this draw, including when run under the test harness in parallel.
fn sample(seed: usize) -> SimGraph {
    let mut rng = Random(0xec18_5ab1_1000_0000 + seed as u64);
    for _ in 0..10_000 {
        let mut r = std::array::from_fn(|_| (rng.range(1, 20), rng.range(1, 20)));
        if seed < 550 {
            return diamond(r);
        }
        let out = seed >= 575;
        r[2] = (1, rng.range(10, 20));
        if out {
            r[0] = (rng.range(5, 20), rng.range(3, 10));
            r[4].1 = rng.range(7, 17);
            r[3].0 = rng.range(4, 20);
        } else {
            r[0] = (rng.range(1, 5), rng.range(10, 20));
            r[3].0 = rng.range(8, 20);
            r[4].1 = rng.range(10, 20);
        }
        let g = diamond(r);
        let optimum = solve(g, &enumerate(g), out);
        if optimum.best != optimum.standalone_only {
            return g;
        }
    }
    panic!("failed to draw a qualifying graph for seed={seed}");
}

// Fingerprint the full serialized allocation (including the normally skipped
// ExactIn evidence) with FNV-1a. Keep the objective and work counts explicit.
fn digest(value: impl serde::Serialize) -> u64 {
    serde_json::to_vec(&value).unwrap().into_iter().fold(0xcbf29ce484222325, |v, b| {
        (v ^ u64::from(b)).wrapping_mul(0x100000001b3)
    })
}

#[derive(Debug, Default, PartialEq)]
struct Observation {
    value: Option<u128>,
    signature: u64,
    search: usize,
    prefix: usize,
    allocation: usize,
}

fn run(g: SimGraph, p: &[Pool], graph: &Graph, out: bool) -> (Observation, bool) {
    let mut record = Observation::default();
    let deferred;
    let total = amount(TOTAL);
    let legs = enumerate(g);
    let mut state = g;
    let (mut paid, mut received) = (0, 0);
    if out {
        let search = xone_routing::exact_out::search(
            graph, p, SELL, BUY, &total, budget(LIMIT), search_execution(),
        ).unwrap();
        assert!(!search_limited!(search), "{g:?}");
        record.search = search.evaluations;
        deferred = !search.candidates.deferred().is_empty();
        for q in search.candidates.iter() {
            let leg = leg_of(&q.edges, &legs, p);
            let trace = trade(&mut { g }, leg, units(q.output_target()), true).unwrap();
            assert_trace(&q.amounts, trace, leg, "standalone ExactOut");
        }
        match exact_out::optimize_with_limits(
            p, &search.candidates, &total, &amount(u64::MAX.into()), limits(LIMIT), execution(),
        ) {
            Ok(result) => {
                assert!(!result.budget_exhausted, "{g:?}");
                record.value = Some(units(&result.allocation.required_input));
                record.signature = digest(&result.allocation);
                record.allocation = result.evaluations;
                let a = &result.allocation;
                assert_eq!(units(&a.required_input) + units(&a.unused_input_budget), units(&a.input_budget));
                assert_eq!(a.target_output, total);
                assert_eq!(*a.gross_output(), total);
                assert!((1..=2).contains(&a.routes.len()));
                for q in &a.routes {
                    let leg = leg_of(&q.edges, &legs, p);
                    let size = units(q.output_target());
                    assert!(size > 0);
                    let trace = trade(&mut state, leg, size, true).unwrap();
                    assert_trace(&q.amounts, trace, leg, "ordered ExactOut");
                    assert_eq!(trace[0], units(&q.amount_in));
                    assert_eq!(trace[leg.len as usize], units(&q.amount_out));
                    paid += trace[0];
                    received += trace[leg.len as usize];
                }
                assert_eq!((paid, received), (units(&a.required_input), TOTAL));
            }
            Err(error) => assert_eq!(error.0, "NO_ROUTE", "{g:?}"),
        }
    } else {
        let search = xone_routing::search(graph, p, SELL, BUY, &total, budget(LIMIT)).unwrap();
        assert!(!search_limited!(search), "{g:?}");
        record.search = search.evaluations;
        record.prefix = search.prefix_evaluations;
        deferred = !search.candidates.deferred().is_empty();
        for q in search.candidates.iter() {
            let leg = leg_of(&q.edges, &legs, p);
            let trace = trade(&mut { g }, leg, units(&q.amount_in), false).unwrap();
            assert_eq!(trace[leg.len as usize], units(&q.amount_out));
        }
        match optimize_with_limits(
            p, &search.candidates, &total, &Amount::zero(), limits(LIMIT), execution(),
        ) {
            Ok(result) => {
                assert!(!result.budget_exhausted, "{g:?}");
                record.value = Some(units(&result.allocation.gross_buy_amount));
                record.signature = digest((&result.allocation, &result.allocation.route_amounts));
                record.allocation = result.evaluations;
                let a = &result.allocation;
                assert_eq!(a.sell_amount, total);
                assert_eq!(a.refund, Amount::zero());
                assert_eq!(a.net_buy_amount, a.gross_buy_amount);
                assert!((1..=2).contains(&a.routes.len()));
                for (k, q) in a.routes.iter().enumerate() {
                    let leg = leg_of(&q.path.edges, &legs, p);
                    let size = units(&q.amount_in);
                    assert!(size > 0);
                    let trace = trade(&mut state, leg, size, false).unwrap();
                    if a.routes.len() > 1 || !a.route_amounts.is_empty() {
                        assert_trace(&a.route_amounts[k].amounts, trace, leg, "ordered ExactIn");
                    }
                    assert_eq!(q.amount_in, q.path.amount_in);
                    assert_eq!(q.amount_out, q.path.amount_out);
                    assert_eq!(trace[leg.len as usize], units(&q.amount_out));
                    paid += trace[0];
                    received += trace[leg.len as usize];
                }
                assert_eq!((paid, received), (TOTAL, units(&a.gross_buy_amount)));
            }
            Err(error) => assert_eq!(error.0, "NO_ROUTE", "{g:?}"),
        }
    }
    (record, deferred)
}

// Pairs of consecutive rows are ExactIn and ExactOut observations for one
// seed. Captured with run() on 8e5cfb75, before adding deferred candidates.
fn old(row: &str) -> Observation {
    let cols: Vec<_> = row.split('\t').collect();
    let v = cols[0].parse().unwrap();
    Observation {
        value: (v != 0).then_some(v),
        signature: u64::from_str_radix(cols[1], 16).unwrap(),
        search: cols[2].parse().unwrap(),
        prefix: cols[3].parse().unwrap(),
        allocation: cols[4].parse().unwrap(),
    }
}

#[test]
fn random_reverse_pairs_match_ordered_oracle_and_old_quotes() {
    let mut baseline = include_str!("../shared_order_221.tsv").lines();
    let mut required = [0usize; 2];
    let mut unchanged = [0usize; 2];
    for seed in 0..600 {
        let g = sample(seed);
        let paths = enumerate(g);
        let p = pools(g);
        let graph = Graph::build(&p).unwrap();
        for (i, out) in [false, true].into_iter().enumerate() {
            let previous = old(baseline.next().unwrap());
            let oracle = solve(g, &paths, out);
            let (result, deferred) = run(g, &p, &graph, out);
            let context = format!("seed={seed}, out={out}, {:?}, {oracle:?}", g.rows());
            assert_eq!(previous.value, oracle.standalone_only, "{context}");
            assert_eq!(result.value, oracle.best, "{context}");
            if let Some(before) = previous.value {
                let now = result.value.unwrap();
                assert!(if out { now <= before } else { now >= before }, "{context}");
            }
            assert!(!deferred || oracle.deferred_possible, "{context}");
            if !deferred {
                assert_eq!(result, previous, "{context}");
                unchanged[i] += 1;
            }
            if oracle.best != oracle.standalone_only {
                assert!(oracle.deferred_possible, "{context}");
                assert_ne!(previous.value, oracle.best, "{context}");
                required[i] += 1;
            }
        }
    }
    assert!(baseline.next().is_none());
    println!("600 graphs [ExactIn, ExactOut] required={required:?} unchanged={unchanged:?}");
    assert!(required.into_iter().all(|n| n >= 20));
    assert!(unchanged.into_iter().all(|n| n > 0));
}

fn unique_plan(g: SimGraph, out: bool) -> Option<(u128, Vec<(usize, u128)>)> {
    let paths = enumerate(g);
    let mut best = None;
    let mut winner = Vec::new();
    let mut count = 0;
    for_each_allocation(paths.len(), TOTAL, 2, |plan| {
        let mut state = g;
        let mut value = 0;
        for &(index, size) in plan {
            let Some(trace) = trade(&mut state, paths[index], size, out) else { return };
            value += trace[if out { 0 } else { paths[index].len as usize }];
        }
        let better = best.is_none_or(|old| if out { value < old } else { value > old });
        if better { best = Some(value); winner = plan.to_vec(); count = 1; }
        else if best == Some(value) { count += 1; }
    });
    (count == 1).then(|| (best.unwrap(), winner))
}

fn deferred_indices(g: SimGraph, out: bool) -> Vec<usize> {
    let p = pools(g);
    let paths = enumerate(g);
    let graph = Graph::build(&p).unwrap();
    let deferred = if out {
        xone_routing::exact_out::search(
            &graph, &p, SELL, BUY, &amount(TOTAL), budget(LIMIT), search_execution(),
        ).unwrap().candidates.deferred().to_vec()
    } else {
        xone_routing::search(&graph, &p, SELL, BUY, &amount(TOTAL), budget(LIMIT))
            .unwrap().candidates.deferred().to_vec()
    };
    deferred.into_iter().map(|(_, edges)| {
        let leg = leg_of(&edges, &paths, &p);
        paths.iter().position(|path| path.hops == leg.hops).unwrap()
    }).collect()
}

#[test]
fn exact_out_deferred_first_and_last_grid_boundaries_are_unique() {
    let cases = [
        ([(106, 878), (52, 2), (32, 13), (26, 8), (104, 10)], 137u128, 7u128),
        ([(1, 12), (2, 20), (17, 5), (5, 10), (6, 2)], 5u128, 1u128),
        ([(12, 4), (25, 13), (1, 17), (12, 15), (7, 12)], 25u128, 1u128),
    ];
    for (rows, expected_input, deferred_output) in cases {
        let g = diamond(rows);
        let (best, plan) = unique_plan(g, true).expect("unique ExactOut oracle optimum");
        assert_eq!(best, expected_input);
        let deferred = deferred_indices(g, true);
        assert!(!deferred.is_empty());
        assert!(plan.iter().any(|&(index, output)| deferred.contains(&index) && output == deferred_output), "plan={plan:?} deferred={deferred:?}");
        let p = pools(g);
        let search = xone_routing::exact_out::search(
            &Graph::build(&p).unwrap(), &p, SELL, BUY, &amount(TOTAL), budget(LIMIT), search_execution(),
        ).unwrap();
        let result = exact_out::optimize_with_limits(
            &p, &search.candidates, &amount(TOTAL), &amount(u64::MAX.into()), limits(LIMIT), execution(),
        ).unwrap();
        assert_eq!(units(&result.allocation.required_input), expected_input);
        let deferred_edges = search.candidates.deferred().first().expect("deferred edge path").1.clone();
        let route_outputs = result.allocation.routes.iter().map(|route| units(route.output_target())).collect::<Vec<_>>();
        assert_eq!(route_outputs.len(), 2);
        let deferred_route = result.allocation.routes.iter().position(|route| route.edges == deferred_edges)
            .expect("selected deferred route");
        assert_eq!(route_outputs[deferred_route], deferred_output);
        assert_eq!(route_outputs[1 - deferred_route], 8 - deferred_output);
    }
}

#[test]
fn exact_in_deferred_boundaries_have_an_independent_oracle_and_probe_both_ends() {
    // This graph has a unique deferred optimum at the final boundary. The
    // exact evaluation count also proves the first boundary was probed.
    let g = diamond([(4, 10), (19, 26), (1, 13), (17, 10), (15, 12)]);
    let (best, plan) = unique_plan(g, false).expect("unique ExactIn oracle optimum");
    assert_eq!(best, 6);
    let deferred = deferred_indices(g, false);
    assert!(plan.iter().any(|&(index, input)| deferred.contains(&index) && input == 1));
    let p = pools(g);
    let search = xone_routing::search(
        &Graph::build(&p).unwrap(), &p, SELL, BUY, &amount(TOTAL), budget(LIMIT),
    ).unwrap();
    let result = optimize_with_limits(
        &p, &search.candidates, &amount(TOTAL), &Amount::zero(), limits(LIMIT), execution(),
    ).unwrap();
    assert_eq!(units(&result.allocation.gross_buy_amount), best);
    assert_eq!(result.evaluations, 52);
    let mut inputs = result.allocation.routes.iter().map(|route| units(&route.amount_in)).collect::<Vec<_>>();
    inputs.sort_unstable();
    assert_eq!(inputs, [1, 7]);
}

#[test]
fn deferred_search_expansion_budget_boundaries_are_exact() {
    let total = amount(TOTAL);
    let mut input_graph = diamond(IN);
    input_graph.pools[3].b = 4;
    input_graph.add(4, 1, 1_000, 1_008);
    let input_pools = pools(input_graph);
    let input_graph = Graph::build(&input_pools).unwrap();
    let exact_in = |max_expansions| xone_routing::search_bounded_with_funds(
        &input_graph, &input_pools, SELL, BUY, &total,
        Budget { max_hops: 4, max_expansions, ..budget(LIMIT) },
        SearchExecution { max_pools_per_hop: Some(64), ..search_execution() },
    );
    let complete = exact_in(18).unwrap();
    assert_eq!(complete.expansions, 17);
    assert!(complete.expansions <= 18);
    match exact_in(17) {
        Ok(search) => assert!(search.budget_exhausted),
        Err(error) => assert_eq!(error.0, "BUDGET_EXHAUSTED"),
    }

    let mut output_graph = diamond(OUT);
    output_graph.pools[1].a = 4;
    output_graph.add(0, 4, 1_000, 1_024);
    let output_pools = pools(output_graph);
    let output_graph = Graph::build(&output_pools).unwrap();
    let exact_out = |max_expansions| xone_routing::exact_out::search(
        &output_graph, &output_pools, SELL, BUY, &total,
        Budget { max_hops: 4, max_expansions, ..budget(LIMIT) }, search_execution(),
    );
    let complete = exact_out(LIMIT).unwrap();
    assert_eq!(complete.expansions, 17);
    assert!(!complete.budget_exhausted);
    match exact_out(16) {
        Ok(search) => assert!(search.budget_exhausted),
        Err(error) => assert_eq!(error.0, "BUDGET_EXHAUSTED"),
    }
}
