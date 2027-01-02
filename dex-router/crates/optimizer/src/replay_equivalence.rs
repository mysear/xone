use super::{
    exact_out, optimize_with_admission, optimize_with_costs, optimize_with_limits,
    OptimizationExecution, OptimizationLimits, RefinementExecution, REFERENCE,
};
use std::time::{Duration, Instant};
use xone_domain::{Amount, Pool};
use xone_protocol_math::work_budget::count_visits;
use xone_routing::{Budget, Graph, SearchExecution};

#[track_caller]
fn compare<T: PartialEq>(run: impl Fn() -> T) -> T {
    let mut expected_visits = 0;
    REFERENCE.set(true);
    let expected = count_visits(&run, |n| expected_visits = n);
    REFERENCE.set(false);
    let actual = count_visits(run, |n| assert_eq!(n, expected_visits));
    assert!(actual == expected, "report, error or callback sequence changed");
    actual
}

fn amount(value: u64) -> Amount {
    Amount(value.into())
}

fn execution() -> OptimizationExecution<'static> {
    OptimizationExecution { budget: None, funds: None }
}

fn refinement() -> RefinementExecution<'static> {
    RefinementExecution {
        execution: execution(),
        refine_until: Instant::now() + Duration::from_secs(60),
    }
}

#[test]
fn randomized_split_reports_and_callbacks_match_reference() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v2-exact-out.json")).unwrap();
    let template: Pool = serde_json::from_value(fixture["grid"]["pools"][0].clone()).unwrap();
    let mut seed = 0xa502_4cb6_9968_3eb1u64;
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed >> 32
    };
    let address = |i: usize| format!("0x{i:040x}");
    let sell = address(1);
    let buy = address(10);
    for case in 0..10 {
        let shared = case % 2 == 1;
        let mut pairs = vec![(1, 2), (2, 10), (1, 3), (3, 10), (1, 4), (4, 10)];
        if !shared {
            pairs.push((1, 5));
        }
        pairs.extend([(if shared { 2 } else { 5 }, 6), (6, 10)]);
        let pools = pairs.into_iter().enumerate().map(|(i, (a, b))| {
            let mut pool = template.clone();
            let data = &mut *pool;
            data.pool_id = address(100 + i);
            data.token0 = address(a);
            data.token1 = address(b);
            data.reserve0 = amount(1_000_000 + random() % 10_000);
            data.reserve1 = amount(1_000_000 + random() % 10_000);
            let swap = data.v2.as_mut().unwrap().swap.as_mut().unwrap();
            swap.raw_balance0 = data.reserve0.clone();
            swap.raw_balance1 = data.reserve1.clone();
            pool
        }).collect::<Vec<_>>();
        let input = amount(250_000 + random() % 1000);
        let output = amount(190_000 + random() % 1000);
        let cap = amount(800_000);
        let cost = amount(random() % 100);
        let parts = 6 + random() as usize % 6;
        let graph = Graph::build(&pools).unwrap();
        let budget = Budget { max_hops: 3, max_candidates: 8, max_expansions: 1000, split_parts: parts };
        let ins = xone_routing::search(&graph, &pools, &sell, &buy, &input, budget).unwrap().candidates;
        let outs = xone_routing::exact_out::search(
            &graph, &pools, &sell, &buy, &output, budget,
            SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        ).unwrap().candidates;
        assert_eq!((ins.len(), outs.len()), (4, 4));
        let limits = OptimizationLimits { parts, max_splits: 3, max_evaluations: 160 };
        let (forward, reverse) = compare(|| (
            optimize_with_limits(&pools, &ins, &input, &cost, limits, execution()),
            exact_out::optimize_with_limits(&pools, &outs, &output, &cap, limits, execution()),
        ));
        let (forward, reverse) = (forward.unwrap(), reverse.unwrap());
        assert_eq!(forward.allocation.routes.len(), 3);
        assert_eq!(reverse.allocation.routes.len(), 3);
        if !shared {
            assert!(forward.independent_grid_evaluations > 0);
            assert!(reverse.independent_grid_evaluations > 0);
        }
        let limited = OptimizationLimits { max_evaluations: 4, ..limits };
        assert!(compare(|| optimize_with_limits(
            &pools, &ins, &input, &cost, limited, execution(),
        )).unwrap().budget_exhausted);
        assert!(compare(|| exact_out::optimize_with_limits(
            &pools, &outs, &output, &cap, limited, execution(),
        )).unwrap().budget_exhausted);

        let priced = OptimizationLimits { max_evaluations: 39, ..limits };
        compare(|| {
            let mut seen_in = Vec::new();
            let mut seen_out = Vec::new();
            let a = optimize_with_costs(&pools, &ins, &input, priced, execution(), &mut |plan| {
                seen_in.push(plan.clone());
                Ok(Some(amount(seen_in.len() as u64)))
            }).unwrap();
            let b = exact_out::optimize_with_costs(
                &pools, &outs, &output, &cap, priced, execution(), &mut |plan| {
                    seen_out.push(plan.clone());
                    Ok(Some(amount(seen_out.len() as u64)))
                },
            ).unwrap();
            assert!(!seen_in.is_empty() && !seen_out.is_empty());
            (a.optimization, b.optimization, serde_json::to_vec(&(a.ranking, b.ranking)).unwrap(),
                seen_in, seen_out)
        });

        let reject_all = case % 4 < 2;
        let (a, b, seen_in, seen_out) = compare(|| {
            let mut seen_in = Vec::new();
            let mut seen_out = Vec::new();
            let a = optimize_with_admission(&pools, &ins, &input, limits, refinement(), &mut |plan| {
                seen_in.push(plan.clone());
                Ok(!reject_all && plan.routes.len() == 1)
            });
            let b = exact_out::optimize_with_admission(
                &pools, &outs, &output, &cap, limits, refinement(), &mut |plan| {
                    seen_out.push(plan.clone());
                    Ok(!reject_all && plan.routes.len() == 1)
                },
            );
            (a, b, seen_in, seen_out)
        });
        assert_eq!((a.is_err(), b.is_err()), (reject_all, reject_all));
        assert!(seen_in.iter().any(|plan| plan.routes.len() > 1));
        assert!(seen_out.iter().any(|plan| plan.routes.len() > 1));
    }
}
