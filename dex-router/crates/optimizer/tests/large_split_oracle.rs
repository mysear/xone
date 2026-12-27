//! Independent bounds and feasible splits for large, disjoint V2/V3 orders.
//! Only the system under test calls routing and optimization routines.
#[path = "large_split_oracle/reference.rs"]
mod reference;

use reference::{price, Case, Route};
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

const TOKEN0: &str = "0x0000000000000000000000000000000000000100";
const TOKEN1: &str = "0x0000000000000000000000000000000000000101";
const PARTS: usize = 8;

fn amount(v: u128) -> Amount {
    Amount(v.into())
}

fn units(v: &Amount) -> u128 {
    (&v.0).try_into().unwrap()
}

// Both widths in ticks are multiples of 60. The anchor is the first tick of
// a bitmap word. The downward swap crosses that initialized tick *before*
// entering the preceding word, the upward swap stays within the initial word.
const WIDE: i32 = 9_000;
const NARROW: i32 = 300;

struct Fixture {
    case: Case,
    anchor: i32,
    current: i32,
}

impl Fixture {
    fn new(mut seed: u64, total: u128, legs: usize, six: bool, out: bool) -> Self {
        let mut draw = |n| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        // One token0 (18 decimals) initially buys about one token1 (6 or
        // 18 decimals). The atomic V2 exchange rate is exactly 1/k^2.
        let (k, anchor) = if six { (1_000_000, -276_480) } else { (1, 0) };
        let current = anchor + 90 + draw(120) as i32;
        let mut depth = || (total / (k * k)) * k * u128::from(6 + draw(5));
        let mut routes = vec![Route::V3 {
            start: price(current),
            tick: price(if out { anchor + NARROW } else { anchor }),
            end: price(if out { anchor + WIDE } else { anchor - WIDE }),
            wide: depth(),
            narrow: depth() / 3,
        }];
        for _ in 1..legs {
            routes.push(Route::V2 { l: depth(), k });
        }
        Self {
            case: Case { total, out, routes },
            anchor,
            current,
        }
    }

    fn pools(&self) -> Vec<Pool> {
        let base: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        self.case
            .routes
            .iter()
            .enumerate()
            .map(|(index, &route)| {
                let mut pool = match route {
                    Route::V2 { l, k } => {
                        assert_eq!(l % k, 0);
                        let mut p = base.pools[0].clone();
                        p.reserve0 = amount(l * k);
                        p.reserve1 = amount(l / k);
                        p.v2 = Some(V2State {
                            swap: None,
                            factory: format!("0x{:040x}", 0x400 + index),
                            code_sha256: "aa".repeat(32),
                        });
                        p
                    }
                    Route::V3 {
                        start,
                        wide,
                        narrow,
                        ..
                    } => {
                        let mut p: Pool = serde_json::from_str(include_str!(
                            "../../../test/contracts/v3-state.json"
                        ))
                        .unwrap();
                        let state = p.v3.as_mut().unwrap();
                        state.tick = self.current;
                        state.sqrt_price_x96 = amount(start);
                        state.liquidity = amount(wide + narrow);
                        let word = self.anchor / (256 * 60);
                        assert_eq!(word * 256 * 60, self.anchor);
                        state.tick_words = (word - 1..=word)
                            .map(|word_pos| V3BitmapWord {
                                word_pos,
                                bitmap: amount(0),
                            })
                            .collect();
                        state.ticks.clear();
                        for (offset, liquidity) in
                            [(-WIDE, wide), (0, narrow), (NARROW, narrow), (WIDE, wide)]
                        {
                            let tick = self.anchor + offset;
                            let compressed = tick / 60;
                            let id = (compressed.div_euclid(256) - word + 1) as usize;
                            state.tick_words[id]
                                .bitmap
                                .0
                                .set_bit(compressed.rem_euclid(256) as u64, true);
                            state.ticks.push(V3Tick {
                                tick,
                                liquidity_gross: amount(liquidity),
                                liquidity_net: if offset <= 0 {
                                    liquidity.to_string()
                                } else {
                                    format!("-{liquidity}")
                                },
                            });
                        }
                        p
                    }
                };
                pool.token0 = TOKEN0.into();
                pool.token1 = TOKEN1.into();
                pool.pool_id = format!("0x{:040x}", 0x200 + index);
                pool
            })
            .collect()
    }
}

#[test]
fn small_relaxations_and_local_witnesses_match_integer_enumeration() {
    for out in [false, true] {
        for legs in [2, 3] {
            let mut crossed = 0;
            for seed in 1..=12 {
                let case = Fixture::new(
                    0x1ead_beef ^ seed,
                    38 + 26 * u128::from(seed),
                    legs,
                    false,
                    out,
                )
                .case;
                let (bound, center) = case.relaxation();
                let (witness, plan) = case.local(center);
                let optimum = case.grid(case.total);
                assert!(
                    !case.better(optimum, bound),
                    "{case:?} optimum={optimum} bound={bound}"
                );
                assert_eq!(witness, optimum, "{case:?} center={center:?} plan={plan:?}");
                crossed += usize::from(
                    plan.iter().all(|&q| q > 0) && case.routes[0].quote(out, plan[0]).1,
                );
            }
            assert!(crossed >= 6, "out={out} legs={legs} crossed={crossed}");
        }
    }
}

#[derive(Debug)]
struct ResultSummary {
    value: u128,
    allocation: Vec<u128>,
    legs: usize,
    crossed: bool,
    exhaustive: bool,
    exhausted: bool,
    refined: bool,
}

fn run(fixture: &Fixture, max_evaluations: usize) -> ResultSummary {
    let case = &fixture.case;
    let total = amount(case.total);
    let pools = fixture.pools();
    let graph = Graph::build(&pools).unwrap();
    let limits = OptimizationLimits {
        parts: PARTS,
        max_splits: pools.len(),
        max_evaluations,
    };
    let budget = Budget {
        split_parts: PARTS,
        max_hops: 1,
        max_candidates: 8,
        max_expansions: 128,
    };
    let execution = OptimizationExecution {
        budget: None,
        funds: None,
    };
    let cutoff = Instant::now() + Duration::from_secs(30);
    let mut used = vec![false; pools.len()];
    let mut specified = 0;
    let mut replay = 0;
    let mut allocation = Vec::new();
    let mut crossed = false;
    let mut outside = false;
    let mut verify = |edges: &[Edge], input: &Amount, output: &Amount| {
        assert_eq!(edges.len(), 1);
        let edge = &edges[0];
        let id = pools
            .iter()
            .position(|p| p.pool_id == edge.pool_id)
            .unwrap();
        assert!(!used[id], "duplicate route {id}");
        used[id] = true;
        assert_eq!(edge.zero_for_one, !case.out);
        assert_eq!(edge.to, if case.out { TOKEN0 } else { TOKEN1 });
        let (q, actual) = if case.out {
            (units(output), units(input))
        } else {
            (units(input), units(output))
        };
        let (value, cross) = case.routes[id].quote(case.out, q);
        assert!(q > 0 && value > 0);
        assert_eq!(value, actual, "{case:?} route={id} q={q}");
        crossed |= cross;
        specified += q;
        allocation.push(q);
        outside |= !(1..=PARTS).any(|i| case.total * i as u128 / PARTS as u128 == specified);
        replay += value;
    };
    let result = if case.out {
        let paths = xone_routing::exact_out::search(
            &graph,
            &pools,
            TOKEN1,
            TOKEN0,
            &total,
            budget,
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
        )
        .unwrap();
        assert!(!paths.budget_exhausted && paths.candidates.len() == pools.len());
        let cap = amount(2 * case.total);
        let r = exact_out::optimize_with_refinement_cutoff(
            &pools,
            &paths.candidates,
            &total,
            &cap,
            limits,
            execution,
            cutoff,
        )
        .unwrap();
        let a = r.allocation;
        assert_eq!(a.target_output, total);
        assert!(a.required_input <= cap);
        for route in &a.routes {
            assert_eq!(
                route.target_output.as_ref().unwrap_or(&route.amount_out),
                &route.amount_out
            );
            assert_eq!(
                route.amounts,
                [route.amount_in.clone(), route.amount_out.clone()]
            );
            verify(&route.edges, &route.amount_in, &route.amount_out);
        }
        assert_eq!(r.selected_outside_grid, outside);
        assert!(r.evaluations <= max_evaluations && !r.refinement_deadline_hit);
        assert_eq!(r.budget_exhausted, r.allocation_limit_hit);
        ResultSummary {
            value: units(&a.required_input),
            allocation,
            legs: a.routes.len(),
            crossed,
            exhaustive: r.grid_exhaustive,
            exhausted: r.budget_exhausted,
            refined: r.off_grid_evaluations > 0,
        }
    } else {
        let paths = xone_routing::search(&graph, &pools, TOKEN0, TOKEN1, &total, budget).unwrap();
        assert!(!paths.budget_exhausted && paths.candidates.len() == pools.len());
        let r = optimize_with_refinement_cutoff(
            &pools,
            &paths.candidates,
            &total,
            &amount(0),
            limits,
            execution,
            cutoff,
        )
        .unwrap();
        let a = r.allocation;
        assert_eq!(a.sell_amount, total);
        assert_eq!(a.gross_buy_amount, a.net_buy_amount);
        for (i, route) in a.routes.iter().enumerate() {
            assert_eq!(route.amount_in, route.path.amount_in);
            assert_eq!(route.amount_out, route.path.amount_out);
            if a.routes.len() > 1 || !a.route_amounts.is_empty() {
                assert_eq!(
                    a.route_amounts[i].amounts,
                    [route.amount_in.clone(), route.amount_out.clone()]
                );
            }
            verify(&route.path.edges, &route.amount_in, &route.amount_out);
        }
        assert_eq!(r.selected_outside_grid, outside);
        assert!(r.evaluations <= max_evaluations && !r.refinement_deadline_hit);
        assert_eq!(r.budget_exhausted, r.allocation_limit_hit);
        ResultSummary {
            value: units(&a.gross_buy_amount),
            allocation,
            legs: a.routes.len(),
            crossed,
            exhaustive: r.grid_exhaustive,
            exhausted: r.budget_exhausted,
            refined: r.off_grid_evaluations > 0,
        }
    };
    assert_eq!(specified, case.total);
    assert_eq!(replay, result.value);
    result
}

// This is a fixed-seed quality regression line for this test corpus, not a
// guarantee for arbitrary inputs.  0.01 ppm is represented without floating
// point as diff * 100_000_000 <= witness.
fn within_quality_regression(out: bool, actual: u128, witness: u128) -> bool {
    if actual == witness || (actual < witness) == out {
        return true;
    }
    actual.abs_diff(witness)
        .checked_mul(100_000_000)
        .is_some_and(|scaled| scaled <= witness)
}

// Floating point is used for reporting only. A negative gap means the
// optimizer improved on the feasible witness.
fn ppm(out: bool, actual: u128, witness: u128) -> f64 {
    let d = actual.abs_diff(witness) as f64 * 1e6 / witness as f64;
    if actual != witness && (actual < witness) == out {
        -d
    } else {
        d
    }
}

#[test]
fn token_scale_splits_respect_bounds_and_declared_grid() {
    for out in [false, true] {
        let direction = if out { "ExactOut" } else { "ExactIn" };
        for legs in [2, 3] {
            let mut gaps = Vec::new();
            let mut crossed = [0, 0];
            let mut magnitudes = [0; 3];
            let mut complete = 0;
            let mut refined = 0;
            let mut exhausted = 0;
            let mut truncated = 0;
            let mut anomalies = 0;
            for six in [false, true] {
                for i in 0..6 {
                    let seed =
                        0x8421_9933_1ead_beef ^ i ^ ((legs as u64) << 32) ^ (u64::from(six) << 48);
                    let tier = i as usize % 3;
                    let total = 10u128.pow([18, 21, 24][tier]) + u128::from(seed % 1_000_003);
                    let fixture = Fixture::new(seed, total, legs, six, out);
                    let case = &fixture.case;
                    let (bound, center) = case.relaxation();
                    let (witness, plan) = case.local(center);
                    let grid = case.grid(PARTS as u128);
                    assert_eq!(plan.iter().sum::<u128>(), total);
                    assert!(plan.iter().all(|&x| x > 0));
                    assert!(case.routes[0].quote(out, plan[0]).1);
                    assert!(
                        !case.better(witness, bound) && !case.better(grid, bound),
                        "{case:?} witness={witness} bound={bound} grid={grid}"
                    );
                    // A tightness check on the reference, never a target for
                    // the production solver. Includes Q96 and per-step rounding.
                    assert!(
                        witness.abs_diff(bound) <= 16,
                        "{case:?} witness={witness} bound={bound}"
                    );
                    let r = run(&fixture, 256);
                    let gap = ppm(out, r.value, witness);
                    assert!(
                        within_quality_regression(out, r.value, witness),
                        "quality regression seed={seed:#x} direction={direction} legs={legs} \
                         actual={} witness={} diff_atoms={} allocation={:?} gap_ppm={gap}",
                        r.value,
                        witness,
                        r.value.abs_diff(witness),
                        r.allocation
                    );
                    let grid_gap = ppm(out, grid, witness);
                    // README (retainedAllocationScope, exhaustiveWithinGrid)
                    // and search.rs: even complete grid coverage makes no
                    // promise about the optimum between grid points. Compare
                    // to the actual discretization loss on this same order.
                    if case.better(grid, r.value) {
                        anomalies += 1;
                        println!("worse than grid {direction} seed={seed:#x} legs={legs} total={total} gap_ppm={gap} grid_gap_ppm={grid_gap} {r:?}");
                    }
                    assert!(!case.better(r.value, bound), "{case:?} {r:?} bound={bound}");
                    if r.exhaustive {
                        complete += 1;
                        assert!(!case.better(grid, r.value), "{case:?} {r:?} grid={grid}");
                    } else {
                        assert!(r.exhausted);
                    }
                    if r.legs == legs && r.crossed {
                        crossed[usize::from(six)] += 1;
                        magnitudes[tier] += 1;
                    }
                    refined += usize::from(r.refined);
                    exhausted += usize::from(r.exhausted);
                    gaps.push(gap);
                    if i == 0 {
                        // Deliberately leave even single-route seeding
                        // incomplete. Report this control separately.
                        let limited = run(&fixture, 1);
                        assert!(limited.exhausted && !limited.exhaustive);
                        assert!(!case.better(limited.value, bound));
                        let limited_gap = ppm(out, limited.value, witness);
                        println!(
                            "truncation control {direction} seed={seed:#x} legs={legs} \
                             gap_ppm={limited_gap:.6} grid_gap_ppm={grid_gap:.6} {limited:?}"
                        );
                        truncated += 1;
                    }
                }
            }
            gaps.sort_by(f64::total_cmp);
            let n = gaps.len();
            let median = (gaps[(n - 1) / 2] + gaps[n / 2]) / 2.0;
            println!(
                "{direction} legs={legs} n={n} crossed(18,6)={crossed:?} \
                 amounts(1e18,1e21,1e24)={magnitudes:?} complete={complete} \
                 refined={refined} exhausted={exhausted} truncated_controls={truncated} \
                 worse_than_grid={anomalies} median_ppm={median:e} max_ppm={:e}",
                gaps[n - 1]
            );
            assert!(crossed.into_iter().all(|n| n >= 5));
            assert!(magnitudes.into_iter().all(|n| n >= 3));
            assert!(n >= 12 && complete >= 10 && refined >= 10 && truncated >= 2);
        }
    }
}
