use std::time::{Duration, Instant};
use xone_domain::{protocols::V2State, Amount, Pool, Snapshot};
use xone_optimizer::{
    exact_out, optimize_with_refinement_cutoff, OptimizationExecution, OptimizationLimits,
};
use xone_routing::{Budget, Graph, SearchExecution};

fn amount(n: u64) -> Amount {
    Amount(n.into())
}

// Three two-hop routes share the final pool. The first two must be tested
// in both orders at the very same quantities before the grid is interrupted.
fn pools(reserves: [(u64, u64); 4]) -> Vec<Pool> {
    let template =
        serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap()
            .pools
            .remove(0);
    reserves
        .into_iter()
        .enumerate()
        .map(|(i, (x, y))| {
            let mut pool = template.clone();
            let token = if i == 3 { 2 } else { 1 };
            pool.pool_id = format!("0x{:040x}", 10 + i);
            pool.token0 = format!("0x{token:040x}");
            pool.token1 = format!("0x{:040x}", token + 1);
            pool.reserve0 = amount(x);
            pool.reserve1 = amount(y);
            pool.v2 = Some(V2State {
                swap: None,
                factory: format!("0x{}", "44".repeat(20)),
                code_sha256: "aa".repeat(32),
            });
            pool
        })
        .collect()
}

const LIMITS: OptimizationLimits = OptimizationLimits {
    parts: 4,
    max_splits: 2,
    max_evaluations: 11,
};
const BUDGET: Budget = Budget {
    split_parts: 4,
    max_hops: 2,
    max_candidates: 8,
    max_expansions: 128,
};

fn execution() -> OptimizationExecution<'static> {
    OptimizationExecution {
        budget: None,
        funds: None,
    }
}

#[test]
fn rejected_half_split_does_not_take_the_last_grid_evaluation_for_a_retry() {
    use xone_optimizer::{cost_scoring::CandidateCost, RefinementExecution};
    let pools = pools([(1000, 3000), (1000, 2000), (1000, 1000), (1000, 1000)]);
    let pools = &pools[..2];
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for (pool, target) in pools.iter().zip([50, 100]) {
        let pair = std::slice::from_ref(pool);
        let graph = Graph::build(pair).unwrap();
        inputs.extend(
            xone_routing::search(
                &graph,
                pair,
                &pool.token0,
                &pool.token1,
                &amount(target),
                BUDGET,
            )
            .unwrap()
            .candidates,
        );
        outputs.extend(
            xone_routing::exact_out::search(
                &graph,
                pair,
                &pool.token0,
                &pool.token1,
                &amount(target),
                BUDGET,
                SearchExecution {
                    max_pools_per_hop: None,
                    control: None,
                    funds: None,
                },
            )
            .unwrap()
            .candidates,
        );
    }
    // Two full orders and four ordered thirds leave just one extra replay.
    let limits = OptimizationLimits {
        parts: 3,
        max_evaluations: 7,
        ..LIMITS
    };
    let refinement = || RefinementExecution {
        execution: execution(),
        refine_until: Instant::now() + Duration::from_secs(10),
    };
    let assess = |first: &Amount| {
        Ok(if first == &amount(50) {
            CandidateCost::ExecutionRejected
        } else {
            CandidateCost::Priced(Amount::zero())
        })
    };
    let exact_in = xone_optimizer::optimize_with_candidate_checks(
        pools,
        &inputs,
        &amount(100),
        limits,
        refinement(),
        &mut |a| assess(&a.routes[0].amount_in),
    )
    .unwrap();
    let exact_out = exact_out::optimize_with_candidate_checks(
        pools,
        &outputs,
        &amount(100),
        &amount(1000),
        limits,
        refinement(),
        &mut |a| assess(a.routes[0].output_target()),
    )
    .unwrap();
    for ranking in [&exact_in.ranking, &exact_out.ranking] {
        assert_eq!(ranking.execution_rejected_candidates, 1);
        assert_eq!(ranking.evaluated_candidates, 7);
    }
    assert!(exact_in.optimization.grid_exhaustive && exact_out.optimization.grid_exhaustive);
    assert_eq!(exact_in.optimization.off_grid_evaluations, 1);
    assert_eq!(exact_out.optimization.off_grid_evaluations, 1);
}

#[test]
fn rejected_equal_capacity_pair_retries_exact_out_in_reverse_before_replacing_routes() {
    use xone_optimizer::{cost_scoring::CandidateCost, RefinementExecution};
    let pools = pools([(1000, 3000), (1000, 2000), (1000, 1000), (1000, 1000)]);
    let pools = &pools[..3];
    let mut paths = xone_routing::exact_out::search(
        &Graph::build(pools).unwrap(),
        pools,
        &pools[0].token0,
        &pools[0].token1,
        &amount(50),
        BUDGET,
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap()
    .candidates;
    paths.sort_by_key(|path| path.edges[0].pool_id.clone());
    for path in &mut paths {
        path.split_seed_output = None;
    }
    let mut attempted = Vec::new();
    let result = exact_out::optimize_with_candidate_checks(
        pools,
        &paths,
        &amount(100),
        &amount(1000),
        OptimizationLimits {
            max_evaluations: 5,
            ..LIMITS
        },
        RefinementExecution {
            execution: execution(),
            refine_until: Instant::now() + Duration::from_secs(10),
        },
        &mut |allocation| {
            if let [a, b] = allocation.routes.as_slice() {
                assert_eq!(a.output_target(), &amount(50));
                assert_eq!(b.output_target(), &amount(50));
                let index = |route: &[xone_routing::Edge]| {
                    paths.iter().position(|p| p.edges == route).unwrap()
                };
                let order = (index(&a.edges), index(&b.edges));
                attempted.push(order);
                if order == (1, 0) {
                    return Ok(CandidateCost::Priced(Amount::zero()));
                }
            }
            Ok(CandidateCost::ExecutionRejected)
        },
    )
    .unwrap();
    assert_eq!(&attempted[..2], &[(0, 1), (1, 0)]);
    assert_eq!(result.optimization.evaluations, 5);
    assert_eq!(result.optimization.off_grid_evaluations, 0);
    assert!(result.optimization.budget_exhausted && !result.optimization.grid_exhaustive);
}

#[test]
fn shared_exact_in_preserves_the_remainder_on_the_route_that_runs_first() {
    let pools = pools([(923, 880), (922, 836), (2000, 500), (2038, 2480)]);
    let total = amount(101);
    let mut paths = xone_routing::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        &pools[0].token0,
        &pools[3].token1,
        &total,
        BUDGET,
    )
    .unwrap()
    .candidates;
    paths.sort_by_key(|path| path.edges[0].pool_id.clone());
    assert_eq!(paths.len(), 3);
    let result = optimize_with_refinement_cutoff(
        &pools,
        &paths,
        &total,
        &Amount::zero(),
        LIMITS,
        execution(),
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(result.budget_exhausted && !result.grid_exhaustive && result.selected_outside_grid);
    assert_eq!(result.evaluations, LIMITS.max_evaluations);
    assert_eq!(result.off_grid_evaluations, 2);
    let routes = &result.allocation.routes;
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0].path.edges[0].pool_id, pools[1].pool_id);
    assert_eq!(routes[0].amount_in, amount(51));
    assert_eq!(routes[1].path.edges[0].pool_id, pools[0].pool_id);
    assert_eq!(routes[1].amount_in, amount(50));
    assert_eq!(result.allocation.gross_buy_amount, amount(102));
}

#[test]
fn shared_exact_out_preserves_the_remainder_on_the_route_that_runs_first() {
    let pools = pools([(1212, 890), (1243, 954), (2000, 500), (2411, 2433)]);
    let total = amount(101);
    let mut paths = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        &pools[0].token0,
        &pools[3].token1,
        &total,
        BUDGET,
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap()
    .candidates;
    paths.sort_by_key(|path| path.edges[0].pool_id.clone());
    for path in &mut paths {
        path.split_seed_output = None;
    }
    assert_eq!(paths.len(), 3);
    let result = exact_out::optimize_with_refinement_cutoff(
        &pools,
        &paths,
        &total,
        &amount(1000),
        LIMITS,
        execution(),
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(result.budget_exhausted && !result.grid_exhaustive && result.selected_outside_grid);
    assert_eq!(result.evaluations, LIMITS.max_evaluations);
    assert_eq!(result.off_grid_evaluations, 2);
    let routes = &result.allocation.routes;
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0].edges[0].pool_id, pools[1].pool_id);
    assert_eq!(routes[0].output_target(), &amount(51));
    assert_eq!(routes[1].edges[0].pool_id, pools[0].pool_id);
    assert_eq!(routes[1].output_target(), &amount(50));
    assert_eq!(result.allocation.required_input, amount(149));
}

// Independent two-hop arithmetic for the reserve-only V2 fixture. The two
// branches share pair 2, so reusing its opening reserves would inflate a split.
fn replay(
    mut reserves: [(u64, u64); 3],
    prefix: bool,
    exact_out: bool,
    first: usize,
    shard: u64,
    total: u64,
) -> Option<u64> {
    let mut score = 0;
    for (branch, mut quantity) in [(first, shard), (1 - first, total - shard)] {
        if quantity == 0 {
            continue;
        }
        let mut edges = if prefix { [2, branch] } else { [branch, 2] };
        if exact_out {
            edges.reverse();
        }
        for index in edges {
            let (x, y) = reserves[index];
            let (dx, dy) = if exact_out {
                (
                    (1000 * x * quantity).div_ceil(997 * (y - quantity)),
                    quantity,
                )
            } else {
                (quantity, 997 * quantity * y / (1000 * x + 997 * quantity))
            };
            if dx == 0 || dy == 0 {
                return None;
            }
            reserves[index] = (x + dx, y - dy);
            quantity = if exact_out { dx } else { dy };
        }
        score += quantity;
    }
    Some(score)
}

#[test]
fn local_refinement_quota_is_not_a_cut_when_both_orders_finish() {
    let reserves = [(1000, 3000); 3];
    let mut pairs = pools([reserves[0]; 4]);
    pairs.remove(2);
    let graph = Graph::build(&pairs).unwrap();
    let sell = &pairs[0].token0;
    let buy = &pairs[2].token1;
    let total = amount(3);
    let budget = Budget {
        split_parts: 2,
        ..BUDGET
    };
    let inputs = xone_routing::search(&graph, &pairs, sell, buy, &total, budget).unwrap();
    let outputs = xone_routing::exact_out::search(
        &graph,
        &pairs,
        sell,
        buy,
        &total,
        budget,
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap();
    assert_eq!((inputs.candidates.len(), outputs.candidates.len()), (2, 2));

    // Each execution order admits one full order, the [1, 2] grid
    // split and its [2, 1] off-grid neighbor. Replay the shared suffix
    // against the reserves left by the first route.
    let scores = |exact_out| {
        (0..2)
            .flat_map(|first| (1..=3).map(move |shard| (first, shard)))
            .map(|(first, shard)| replay(reserves, false, exact_out, first, shard, 3).unwrap())
            .collect::<Vec<_>>()
    };
    let best_buy = amount(scores(false).into_iter().max().unwrap());
    let best_sell = amount(scores(true).into_iter().min().unwrap());
    for max_evaluations in [5, 6, 7] {
        let limits = OptimizationLimits {
            parts: 2,
            max_evaluations,
            ..LIMITS
        };
        let end = Instant::now() + Duration::from_secs(10);
        let input = optimize_with_refinement_cutoff(
            &pairs,
            &inputs.candidates,
            &total,
            &Amount::zero(),
            limits,
            execution(),
            end,
        )
        .unwrap();
        let output = exact_out::optimize_with_refinement_cutoff(
            &pairs,
            &outputs.candidates,
            &total,
            &amount(1000),
            limits,
            execution(),
            end,
        )
        .unwrap();
        assert_eq!(input.allocation.gross_buy_amount, best_buy);
        assert_eq!(output.allocation.required_input, best_sell);
        assert!(input.grid_exhaustive && output.grid_exhaustive);
        let expected = max_evaluations.min(6);
        assert_eq!(
            (input.evaluations, output.evaluations),
            (expected, expected)
        );
        assert_eq!(
            (input.off_grid_evaluations, output.off_grid_evaluations),
            (expected - 4, expected - 4)
        );
        let truncated = max_evaluations < 6;
        assert_eq!(
            (input.budget_exhausted, output.budget_exhausted),
            (truncated, truncated),
            "max_evaluations={max_evaluations}"
        );
        assert_eq!(
            (input.allocation_limit_hit, output.allocation_limit_hit),
            (truncated, truncated),
            "max_evaluations={max_evaluations}"
        );
    }
}

#[test]
fn topology_quota_reports_unvisited_order_after_integer_refinement() {
    use xone_optimizer::{cost_scoring::CandidateCost, RefinementExecution};
    for (out, n, reserves) in [(false, 256, (1000, 3000)), (true, 160, (3000, 1000))] {
        let mut pairs = pools([reserves; 4]);
        pairs.remove(2);
        let graph = Graph::build(&pairs).unwrap();
        let sell = &pairs[0].token0;
        let buy = &pairs[2].token1;
        let total = amount(n);
        let budget = Budget { split_parts: 2, ..BUDGET };
        for cap in [34, 35] {
            let limits = OptimizationLimits { parts: 2, max_evaluations: cap, ..LIMITS };
            let refinement = RefinementExecution {
                execution: execution(),
                refine_until: Instant::now() + Duration::from_secs(10),
            };
            // Price the two orders around different centers. At 34 evaluations
            // all queued work drains, but the first order ends just before
            // trying its best quantities in reverse order.
            let mut reversed = false;
            let mut fee = |id: &str, shard: &Amount, gross: &Amount| {
                let x = shard.to_string().parse::<u64>().unwrap();
                let y = gross.to_string().parse::<u64>().unwrap();
                let penalty = if x == n {
                    1000
                } else if id == pairs[0].pool_id {
                    x.abs_diff(12)
                } else {
                    reversed |= x == n - 12;
                    500 + x.abs_diff(n / 2)
                };
                let base = if out { 10_000u64.checked_sub(y).unwrap() } else { 1000 + y };
                Ok(CandidateCost::Priced(amount(base + penalty)))
            };
            let (evaluations, cut, pending) = if out {
                let paths = xone_routing::exact_out::search(
                    &graph, &pairs, sell, buy, &total, budget,
                    SearchExecution { max_pools_per_hop: None, control: None, funds: None },
                ).unwrap();
                let o = exact_out::optimize_with_candidate_checks(
                    &pairs, &paths.candidates, &total, &amount(999_999), limits, refinement,
                    &mut |a| {
                        let first = &a.routes[0];
                        fee(&first.edges[0].pool_id, first.output_target(), &a.required_input)
                    },
                ).unwrap().optimization;
                (o.evaluations, o.allocation_limit_hit, o.off_grid_pending)
            } else {
                let paths = xone_routing::search(&graph, &pairs, sell, buy, &total, budget).unwrap();
                let o = xone_optimizer::optimize_with_candidate_checks(
                    &pairs, &paths.candidates, &total, limits, refinement,
                    &mut |a| {
                        let first = &a.routes[0];
                        fee(&first.path.edges[0].pool_id, &first.amount_in, &a.gross_buy_amount)
                    },
                ).unwrap().optimization;
                (o.evaluations, o.allocation_limit_hit, o.off_grid_pending)
            };
            assert_eq!(evaluations, cap);
            assert_eq!(reversed, cap == 35);
            assert_eq!(cut, !reversed, "out={out}, cap={cap}");
            assert_eq!(pending, usize::from(!reversed));
        }
    }
}

#[test]
fn shared_prefix_and_suffix_reach_the_integer_oracle_in_each_direction() {
    for (prefix, reserves, expected) in [
        (
            false,
            [(416, 486), (428, 404), (349, 255)],
            [(38, 37), (118, 119)],
        ),
        (
            true,
            [(260, 232), (325, 332), (374, 501)],
            [(60, 59), (62, 64)],
        ),
    ] {
        let mut pairs = pools([reserves[0], reserves[1], (1, 1), reserves[2]]);
        pairs.remove(2);
        if prefix {
            for (i, pool) in pairs.iter_mut().enumerate() {
                let token = if i == 2 { 1 } else { 2 };
                pool.token0 = format!("0x{token:040x}");
                pool.token1 = format!("0x{:040x}", token + 1);
            }
        }
        let sell = format!("0x{:040x}", 1);
        let buy = format!("0x{:040x}", 3);
        let graph = Graph::build(&pairs).unwrap();
        let total = amount(61);
        let inputs = xone_routing::search(&graph, &pairs, &sell, &buy, &total, BUDGET).unwrap();
        let outputs = xone_routing::exact_out::search(
            &graph,
            &pairs,
            &sell,
            &buy,
            &total,
            BUDGET,
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
        )
        .unwrap();
        assert_eq!(inputs.candidates.len(), 2);
        assert_eq!(outputs.candidates.len(), 2);
        for exact_out in [false, true] {
            let mut oracle = Vec::new();
            for first in 0..2 {
                for shard in 1..=61 {
                    if let Some(score) = replay(reserves, prefix, exact_out, first, shard, 61) {
                        oracle.push((score, first, shard));
                    }
                }
            }
            oracle.sort_by_key(|&(score, _, _)| if exact_out { score } else { u64::MAX - score });
            let (score, first, shard) = oracle[0];
            assert_ne!(score, oracle[1].0);
            let grid = oracle
                .iter()
                .find(|(_, _, n)| [15, 30, 45, 61].contains(n))
                .unwrap();
            assert_eq!((score, grid.0), expected[usize::from(exact_out)]);
            for max_evaluations in [121, 122] {
                let limits = OptimizationLimits {
                    max_evaluations,
                    ..LIMITS
                };
                let end = Instant::now() + Duration::from_secs(10);
                let branch = usize::from(prefix);
                let (evaluations, extra, pending, truncated) = if exact_out {
                    let q = exact_out::optimize_with_refinement_cutoff(
                        &pairs,
                        &outputs.candidates,
                        &total,
                        &amount(1000),
                        limits,
                        execution(),
                        end,
                    )
                    .unwrap();
                    if max_evaluations == 122 {
                        assert_eq!(q.allocation.required_input, amount(score));
                        let route = &q.allocation.routes[0];
                        assert_eq!(route.edges[branch].pool_id, pairs[first].pool_id);
                        assert_eq!(route.output_target(), &amount(shard));
                    }
                    (
                        q.evaluations,
                        q.off_grid_evaluations,
                        q.off_grid_pending,
                        q.budget_exhausted,
                    )
                } else {
                    let q = optimize_with_refinement_cutoff(
                        &pairs,
                        &inputs.candidates,
                        &total,
                        &Amount::zero(),
                        limits,
                        execution(),
                        end,
                    )
                    .unwrap();
                    if max_evaluations == 122 {
                        assert_eq!(q.allocation.gross_buy_amount, amount(score));
                        let route = &q.allocation.routes[0];
                        assert_eq!(route.path.edges[branch].pool_id, pairs[first].pool_id);
                        assert_eq!(route.amount_in, amount(shard));
                    }
                    (
                        q.evaluations,
                        q.off_grid_evaluations,
                        q.off_grid_pending,
                        q.budget_exhausted,
                    )
                };
                assert_eq!(evaluations, max_evaluations);
                assert_eq!(extra, evaluations - 8);
                assert_eq!(pending, 122 - evaluations);
                assert_eq!(truncated, pending != 0);
            }
        }
    }
}
