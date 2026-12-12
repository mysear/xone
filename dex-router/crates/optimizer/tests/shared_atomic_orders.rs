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
