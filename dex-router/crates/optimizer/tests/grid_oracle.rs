use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};
use xone_domain::{protocols::V2State, Amount, Pool, Snapshot};
use xone_optimizer::{
    evaluate_allocation, optimize_with_limits, optimize_with_refinement_cutoff, AllocatedRoute,
    OptimizationExecution, OptimizationLimits,
};
use xone_routing::{Budget, Graph, PathQuote};

fn amount(value: u64) -> Amount {
    Amount::checked(value.into()).unwrap()
}

fn pool(id: &str, a: &str, b: &str, x: u64, y: u64) -> Pool {
    let mut p: Pool =
        serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap()
            .pools[0]
            .clone();
    p.pool_id = id.into();
    p.token0 = a.into();
    p.token1 = b.into();
    p.reserve0 = amount(x);
    p.reserve1 = amount(y);
    p
}

const SELL: &str = "0x0000000000000000000000000000000000000011";
const BUY: &str = "0x0000000000000000000000000000000000000022";

fn bound_pool(id: u8, x: u64, y: u64) -> Pool {
    let mut p = pool(&format!("0x{id:040x}"), SELL, BUY, x, y);
    p.v2 = Some(V2State {
        swap: None,
        factory: format!("0x{}", "44".repeat(20)),
        code_sha256: "aa".repeat(32),
    });
    p
}

fn capacity_pool_rate(id: u8, cap: u64, rate_percent: u64) -> Pool {
    let mut p = bound_pool(id, 1, 1);
    let max = BigUint::from(1u8) << 112u32;
    p.reserve0 = Amount::checked(max.clone() - BigUint::from(cap) - 1u8).unwrap();
    p.reserve1 = Amount::checked(max * BigUint::from(rate_percent) / 100u8 - 1u8).unwrap();
    p
}

fn direct_paths(pools: &[Pool], input: u64) -> Vec<PathQuote> {
    pools
        .iter()
        .map(|pool| PathQuote {
            amount_in: amount(input),
            edges: vec![xone_routing::Edge {
                pool_id: pool.pool_id.clone(),
                protocol: pool.protocol.clone(),
                from_token: None,
                to: BUY.into(),
                zero_for_one: true,
                orca_two_hop: false,
            }],
            tokens: vec![SELL.into(), BUY.into()],
            amount_out: Amount::zero(),
        })
        .collect()
}
fn candidates(pools: &[Pool], input: u64, parts: usize) -> Vec<PathQuote> {
    candidates_for_pair(pools, "A", "C", input, parts)
}
fn candidates_for_pair(
    pools: &[Pool],
    sell: &str,
    buy: &str,
    input: u64,
    parts: usize,
) -> Vec<PathQuote> {
    xone_routing::search(
        &Graph::build(pools).unwrap(),
        pools,
        sell,
        buy,
        &amount(input),
        Budget {
            split_parts: parts,
            max_hops: 3,
            max_candidates: 32,
            max_expansions: 10_000,
        },
    )
    .unwrap()
    .candidates
    .into_iter().collect()
}

#[test]
fn fixed_activation_cost_prefers_less_negative_single_route() {
    let pools = [bound_pool(1, 100, 100), bound_pool(2, 100, 100)];
    let input = amount(100);
    let paths = candidates_for_pair(&pools, SELL, BUY, 100, 2);
    let result = optimize_with_limits(
        &pools,
        &paths,
        &input,
        &amount(60),
        OptimizationLimits { parts: 2, max_splits: 2, max_evaluations: 128 },
        OptimizationExecution { budget: None, funds: None },
    )
    .unwrap();
    assert_eq!(result.allocation.routes.len(), 1);
    assert_eq!(result.allocation.net_buy_amount, amount(0));
}

#[test]
fn refinement_cutoff_keeps_a_complete_exact_in_allocation_and_honors_cancellation() {
    let pools = [
        pool("a", "A", "C", 1000, 1020),
        pool("b", "A", "C", 1000, 1010),
    ];
    let paths = candidates(&pools, 101, 4);
    let input = amount(101);
    let cutoff = Instant::now();
    let cancelled = AtomicBool::new(false);
    let deadline = cutoff + Duration::from_secs(10);
    let limit = OptimizationLimits {
        parts: 4,
        max_splits: 2,
        max_evaluations: 32,
    };
    let search = || {
        optimize_with_refinement_cutoff(
            &pools,
            &paths,
            &input,
            &Amount::zero(),
            limit,
            OptimizationExecution {
                budget: Some((&cancelled, deadline)),
                funds: None,
            },
            cutoff,
        )
    };
    let result = search().unwrap();
    assert!(result.refinement_deadline_hit && result.budget_exhausted && !result.grid_exhaustive);
    assert_eq!(result.allocation.sell_amount, input);
    assert_eq!(result.allocation.routes.len(), 1);
    assert_eq!(
        result.allocation.gross_buy_amount,
        result.single_route_baseline.unwrap().gross_buy_amount
    );
    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(search().err().unwrap().0, "BUDGET_EXHAUSTED");
}

#[test]
fn both_admission_paths_keep_an_executable_fallback_after_rejecting_the_grid_winner() {
    let pools = [bound_pool(10, 1000, 1020), bound_pool(11, 1000, 1010)];
    let limits = OptimizationLimits {
        parts: 4,
        max_splits: 2,
        max_evaluations: 64,
    };
    let refinement = || xone_optimizer::RefinementExecution {
        execution: OptimizationExecution { budget: None, funds: None },
        refine_until: Instant::now() + Duration::from_secs(30),
    };
    let input = amount(101);
    let paths = candidates_for_pair(&pools, SELL, BUY, 101, limits.parts);
    let mut exact_in_rejections = 0;
    let exact_in = xone_optimizer::optimize_with_admission(
        &pools, &paths, &input, limits, refinement(),
        &mut |allocation| {
            let allowed = allocation.routes.len() == 1;
            exact_in_rejections += usize::from(!allowed);
            Ok(allowed)
        },
    ).unwrap();
    assert!(exact_in.independent_grid_evaluations > 0);
    assert!(exact_in_rejections > 0);
    assert_eq!(exact_in.allocation.routes.len(), 1);
    assert_eq!(exact_in.allocation.sell_amount, input);
    assert_eq!(exact_in.allocation.routes[0].path.edges[0].pool_id, pools[0].pool_id);

    let output = amount(101);
    let max_input = amount(200);
    let paths = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        SELL,
        BUY,
        &output,
        Budget { split_parts: limits.parts, max_hops: 1, max_candidates: 2, max_expansions: 64 },
        xone_routing::SearchExecution { max_pools_per_hop: None, control: None, funds: None },
    ).unwrap().candidates;
    let mut exact_out_rejections = 0;
    let exact_out = xone_optimizer::exact_out::optimize_with_admission(
        &pools, &paths, &output, &max_input, limits, refinement(),
        &mut |allocation| {
            let allowed = allocation.routes.len() == 1;
            exact_out_rejections += usize::from(!allowed);
            Ok(allowed)
        },
    ).unwrap();
    assert!(exact_out.independent_grid_evaluations > 0);
    assert!(exact_out_rejections > 0);
    assert_eq!(exact_out.allocation.routes.len(), 1);
    assert_eq!(exact_out.allocation.target_output, output);
    assert!(exact_out.allocation.required_input <= max_input);
    assert_eq!(exact_out.allocation.routes[0].edges[0].pool_id, pools[0].pool_id);
}

#[test]
fn both_admission_paths_replay_a_ranked_grid_alternative_before_ordered_search() {
    let pools = [bound_pool(10, 3, 12), bound_pool(11, 3, 12)];
    let limits = OptimizationLimits {
        parts: 4,
        max_splits: 2,
        max_evaluations: 64,
    };
    let refinement = || xone_optimizer::RefinementExecution {
        execution: OptimizationExecution { budget: None, funds: None },
        refine_until: Instant::now() + Duration::from_secs(30),
    };
    // Four atoms in four parts leaves no off-grid allocation to seed first.
    let total = amount(4);
    let paths = candidates_for_pair(&pools, SELL, BUY, 4, limits.parts);
    let run_exact_in = |reject_first: bool| {
        let mut first_split = None;
        xone_optimizer::optimize_with_admission(
            &pools, paths.as_slice(), &total, limits, refinement(),
            &mut |allocation| {
                if allocation.routes.len() != 2 {
                    return Ok(false);
                }
                let first = &allocation.routes[0];
                let key = (first.path.edges[0].pool_id.clone(), first.amount_in.clone());
                let rejected = first_split.get_or_insert_with(|| key.clone());
                Ok(!reject_first || *rejected != key)
            },
        ).unwrap()
    };
    let exact_in = run_exact_in(false);
    let exact_in_alternative = run_exact_in(true);
    assert!(exact_in.independent_grid_evaluations > 0);
    assert_eq!(
        exact_in_alternative.independent_grid_evaluations,
        exact_in.independent_grid_evaluations + 1,
    );
    assert_eq!(exact_in_alternative.allocation.sell_amount, total);
    assert_eq!(exact_in_alternative.allocation.routes.len(), 2);

    let mut paths = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        SELL,
        BUY,
        &total,
        Budget { split_parts: limits.parts, max_hops: 1, max_candidates: 2, max_expansions: 64 },
        xone_routing::SearchExecution { max_pools_per_hop: None, control: None, funds: None },
    ).unwrap().candidates;
    for path in &mut paths {
        path.split_seed_output = None;
    }
    let max_input = amount(10);
    let run_exact_out = |reject_first: bool| {
        let mut first_split = None;
        xone_optimizer::exact_out::optimize_with_admission(
            &pools, &paths, &total, &max_input, limits, refinement(),
            &mut |allocation| {
                if allocation.routes.len() != 2 {
                    return Ok(false);
                }
                let first = &allocation.routes[0];
                let key = (first.edges[0].pool_id.clone(), first.output_target().clone());
                let rejected = first_split.get_or_insert_with(|| key.clone());
                Ok(!reject_first || *rejected != key)
            },
        ).unwrap()
    };
    let exact_out = run_exact_out(false);
    let exact_out_alternative = run_exact_out(true);
    assert!(exact_out.independent_grid_evaluations > 0);
    assert_eq!(
        exact_out_alternative.independent_grid_evaluations,
        exact_out.independent_grid_evaluations + 1,
    );
    assert_eq!(exact_out_alternative.allocation.target_output, total);
    assert!(exact_out_alternative.allocation.required_input <= max_input);
    assert_eq!(exact_out_alternative.allocation.routes.len(), 2);
}

#[test]
fn both_independent_grids_skip_a_rejected_seed_and_try_another_execution_order() {
    let pools = [bound_pool(10, 3, 12), bound_pool(11, 3, 12)];
    let graph = Graph::build(&pools).unwrap();
    let limits = OptimizationLimits { parts: 4, max_splits: 2, max_evaluations: 64 };
    let budget = Budget { split_parts: limits.parts, max_hops: 1, max_candidates: 2, max_expansions: 64 };
    let total = amount(4);
    let refinement = || xone_optimizer::RefinementExecution {
        execution: OptimizationExecution { budget: None, funds: None },
        refine_until: Instant::now() + Duration::from_secs(30),
    };

    let mut paths = xone_routing::search(&graph, &pools, SELL, BUY, &total, budget).unwrap();
    paths.split_seed = vec![(0, amount(2)), (1, amount(2))];
    let rejected = paths.candidates[0].edges[0].pool_id.clone();
    let mut seed_checks = 0;
    let exact_in = xone_optimizer::optimize_with_admission(
        &pools, xone_optimizer::ExactInCandidates::from_search(&paths), &total, limits, refinement(),
        &mut |allocation| {
            let first = &allocation.routes[0];
            let balanced = allocation.routes.len() == 2 && first.amount_in == amount(2);
            let seed = balanced && first.path.edges[0].pool_id == rejected;
            seed_checks += usize::from(seed);
            Ok(balanced && !seed)
        },
    ).unwrap();
    assert_eq!(seed_checks, 1);
    assert!(exact_in.independent_grid_evaluations > 0);
    assert_eq!(exact_in.allocation.gross_buy_amount, amount(8));
    assert_ne!(exact_in.allocation.routes[0].path.edges[0].pool_id, rejected);

    let mut paths = xone_routing::exact_out::search(
        &graph, &pools, SELL, BUY, &total, budget,
        xone_routing::SearchExecution { max_pools_per_hop: None, control: None, funds: None },
    ).unwrap().candidates;
    for path in &mut paths {
        path.split_seed_output = Some(amount(2));
    }
    let rejected = paths[0].edges[0].pool_id.clone();
    let mut seed_checks = 0;
    let exact_out = xone_optimizer::exact_out::optimize_with_admission(
        &pools, &paths, &total, &amount(10), limits, refinement(),
        &mut |allocation| {
            let first = &allocation.routes[0];
            let balanced = allocation.routes.len() == 2 && first.output_target() == &amount(2);
            let seed = balanced && first.edges[0].pool_id == rejected;
            seed_checks += usize::from(seed);
            Ok(balanced && !seed)
        },
    ).unwrap();
    assert_eq!(seed_checks, 1);
    assert!(exact_out.independent_grid_evaluations > 0);
    assert_eq!(exact_out.allocation.required_input, amount(2));
    assert_ne!(exact_out.allocation.routes[0].edges[0].pool_id, rejected);
}

#[test]
fn fallback_companion_survives_tight_candidate_and_allocation_limits() {
    let pools = [
        bound_pool(10, 1100, 1100),
        bound_pool(11, 10, 28),
        bound_pool(12, 1000, 1000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let total = amount(400);
    let budget = Budget {
        split_parts: 32,
        max_hops: 1,
        max_candidates: 2,
        max_expansions: 512,
    };
    let limits = OptimizationLimits { parts: 1, max_splits: 2, max_evaluations: 2 };
    let execution = OptimizationExecution { budget: None, funds: None };
    let refine_until = || Instant::now() + Duration::from_secs(30);

    let paths = xone_routing::search(&graph, &pools, SELL, BUY, &total, budget).unwrap();
    assert_eq!(paths.candidate_limit_dropped, 1);
    assert_eq!(paths.split_seed.len(), 2);
    for (index, input) in &paths.split_seed {
        assert_ne!(paths.candidates[*index].edges[0].pool_id, pools[1].pool_id);
        assert_eq!(*input, amount(200));
    }
    let exact_in = optimize_with_refinement_cutoff(
        &pools,
        xone_optimizer::ExactInCandidates::from_search(&paths),
        &total,
        &Amount::zero(),
        limits,
        execution,
        refine_until(),
    ).unwrap();
    assert_eq!(exact_in.evaluations, 2);
    assert_eq!(exact_in.allocation.routes.len(), 2);
    assert_eq!(exact_in.allocation.sell_amount, total);
    assert!(exact_in.allocation.gross_buy_amount > amount(300));

    let paths = xone_routing::exact_out::search(
        &graph, &pools, SELL, BUY, &total, budget,
        xone_routing::SearchExecution { max_pools_per_hop: None, control: None, funds: None },
    ).unwrap();
    assert_eq!(paths.candidate_limit_dropped, 1);
    for candidate in &paths.candidates {
        assert_ne!(candidate.edges[0].pool_id, pools[1].pool_id);
        assert_eq!(candidate.split_seed_output, Some(amount(200)));
    }
    let exact_out = xone_optimizer::exact_out::optimize_with_refinement_cutoff(
        &pools, &paths.candidates, &total, &amount(700), limits, execution, refine_until(),
    ).unwrap();
    assert_eq!(exact_out.evaluations, 2);
    assert_eq!(exact_out.allocation.routes.len(), 2);
    assert_eq!(exact_out.allocation.target_output, total);
    assert!(exact_out.allocation.required_input < amount(500));
}

#[test]
fn raw_refinement_stops_at_the_bound_while_fee_ranking_keeps_searching() {
    use xone_optimizer::{exact_out, optimize_with_costs_and_refinement, RefinementExecution};

    let pools = [bound_pool(1, 1000, 2000), bound_pool(2, 1000, 1100)];
    let input = amount(100);
    let output = amount(181);
    let limits = OptimizationLimits {
        parts: 32,
        max_splits: 2,
        max_evaluations: 16,
    };
    let start = Instant::now();
    let cancel = AtomicBool::new(false);
    let execution = || OptimizationExecution {
        budget: Some((&cancel, start + Duration::from_secs(10))),
        funds: None,
    };
    let cutoff = start + Duration::from_secs(5);
    let paths = candidates_for_pair(&pools, SELL, BUY, 100, 32);
    let inside = optimize_with_refinement_cutoff(
        &pools,
        &paths,
        &input,
        &Amount::zero(),
        limits,
        execution(),
        cutoff,
    )
    .unwrap();
    assert_eq!(inside.allocation.gross_buy_amount, output);
    assert!(
        inside.attained_amount_bound.is_some()
            && !inside.budget_exhausted
            && !inside.grid_exhaustive
    );
    assert_eq!(inside.evaluations, paths.len());

    let mut compared = 0;
    let priced = optimize_with_costs_and_refinement(
        &pools,
        &paths,
        &input,
        limits,
        RefinementExecution {
            execution: execution(),
            refine_until: cutoff,
        },
        &mut |_| {
            compared += 1;
            Ok(Some(Amount::zero()))
        },
    )
    .unwrap();
    assert!(priced.optimization.attained_amount_bound.is_none() && compared > paths.len());

    let graph = Graph::build(&pools).unwrap();
    let reverse = xone_routing::exact_out::search(
        &graph,
        &pools,
        SELL,
        BUY,
        &output,
        Budget {
            split_parts: 32,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 16,
        },
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap();
    let outside = exact_out::optimize_with_refinement_cutoff(
        &pools,
        &reverse.candidates,
        &output,
        &amount(1000),
        limits,
        execution(),
        cutoff,
    )
    .unwrap();
    assert_eq!(outside.allocation.required_input, input);
    assert_eq!(outside.allocation.gross_output(), &output);
    assert!(
        outside.attained_amount_bound.is_some()
            && !outside.budget_exhausted
            && !outside.grid_exhaustive
    );
    assert_eq!(outside.evaluations, reverse.candidates.len());
}

#[test]
fn margin_guided_integer_split_improves_both_grid_objectives() {
    use xone_optimizer::exact_out;

    let pools = [bound_pool(1, 1000, 2000), bound_pool(2, 1000, 2000)];
    let limits = OptimizationLimits {
        parts: 3,
        max_splits: 2,
        max_evaluations: 64,
    };
    let start = Instant::now();
    let cancel = AtomicBool::new(false);
    let execution = || OptimizationExecution {
        budget: Some((&cancel, start + Duration::from_secs(10))),
        funds: None,
    };
    let cutoff = start + Duration::from_secs(5);
    let input = amount(102);
    let paths = candidates_for_pair(&pools, SELL, BUY, 102, limits.parts);
    let fixed =
        optimize_with_limits(&pools, &paths, &input, &Amount::zero(), limits, execution()).unwrap();
    let guided = optimize_with_refinement_cutoff(
        &pools,
        &paths,
        &input,
        &Amount::zero(),
        limits,
        execution(),
        cutoff,
    )
    .unwrap();
    assert_eq!(fixed.allocation.gross_buy_amount, amount(191));
    assert_eq!(guided.allocation.gross_buy_amount, amount(193));
    assert_eq!(guided.allocation.sell_amount, input);
    assert!(
        guided.grid_exhaustive && guided.off_grid_evaluations > 0 && guided.selected_outside_grid
    );
    assert_eq!(guided.allocation.routes.len(), 2);

    let target = amount(108);
    let graph = Graph::build(&pools).unwrap();
    let reverse = xone_routing::exact_out::search(
        &graph,
        &pools,
        SELL,
        BUY,
        &target,
        Budget {
            split_parts: 3,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 64,
        },
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap();
    let cap = amount(56);
    let fixed = exact_out::optimize_with_limits(
        &pools,
        &reverse.candidates,
        &target,
        &amount(1000),
        limits,
        execution(),
    )
    .unwrap();
    assert_eq!(fixed.allocation.required_input, amount(57));
    let guided = exact_out::optimize_with_refinement_cutoff(
        &pools,
        &reverse.candidates,
        &target,
        &cap,
        limits,
        execution(),
        cutoff,
    )
    .unwrap();
    assert_eq!(guided.allocation.required_input, cap);
    assert_eq!(guided.allocation.gross_output(), &target);
    assert!(
        guided.grid_exhaustive && guided.off_grid_evaluations > 0 && guided.selected_outside_grid
    );
    assert!(guided
        .allocation
        .routes
        .iter()
        .all(|route| *route.output_target() == amount(54)));
}
#[test]
fn priced_single_route_does_not_stop_split_refinement() {
    use xone_optimizer::{exact_out, optimize_with_costs_and_refinement, RefinementExecution};

    let pools = [bound_pool(1, 1000, 2000), bound_pool(2, 1000, 2000)];
    let limits = OptimizationLimits {
        parts: 3,
        max_splits: 2,
        max_evaluations: 64,
    };
    let refinement = || RefinementExecution {
        execution: OptimizationExecution {
            budget: None,
            funds: None,
        },
        refine_until: Instant::now() + Duration::from_secs(5),
    };
    let paths = candidates_for_pair(&pools, SELL, BUY, 102, limits.parts);
    let exact_in = optimize_with_costs_and_refinement(
        &pools,
        &paths,
        &amount(102),
        limits,
        refinement(),
        &mut |allocation| {
            let mut sizes: Vec<_> = allocation
                .routes
                .iter()
                .map(|route| &route.amount_in)
                .collect();
            sizes.sort_unstable();
            Ok(Some(
                if sizes.len() == 1 || sizes == [&amount(43), &amount(59)] {
                    Amount::zero()
                } else {
                    amount(1000)
                },
            ))
        },
    )
    .unwrap();
    assert_eq!(exact_in.optimization.allocation.routes.len(), 2);
    assert!(exact_in.optimization.selected_outside_grid);
    assert_eq!(
        exact_in.ranking.selected_cost_token_units,
        Some(Amount::zero())
    );

    let output = amount(108);
    let reverse = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        SELL,
        BUY,
        &output,
        Budget {
            split_parts: limits.parts,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 64,
        },
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap();
    let exact_out = exact_out::optimize_with_costs_and_refinement(
        &pools,
        &reverse.candidates,
        &output,
        &amount(1000),
        limits,
        refinement(),
        &mut |allocation| {
            let mut sizes: Vec<_> = allocation
                .routes
                .iter()
                .map(|route| route.output_target())
                .collect();
            sizes.sort_unstable();
            Ok(Some(if sizes == [&amount(45), &amount(63)] {
                Amount::zero()
            } else if sizes.len() == 1 {
                amount(3)
            } else {
                amount(1000)
            }))
        },
    )
    .unwrap();
    assert_eq!(exact_out.optimization.allocation.routes.len(), 2);
    assert!(exact_out.optimization.selected_outside_grid);
    assert_eq!(
        exact_out.ranking.selected_cost_token_units,
        Some(Amount::zero())
    );
}

fn optimize(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u64,
    parts: usize,
    splits: usize,
    cap: usize,
    cost: u64,
) -> xone_optimizer::OptimizationResult {
    optimize_with_limits(
        pools,
        paths,
        &amount(input),
        &amount(cost),
        OptimizationLimits {
            parts,
            max_splits: splits,
            max_evaluations: cap,
        },
        OptimizationExecution {
            budget: None,
            funds: None,
        },
    )
    .unwrap()
}

// Independent small-integer CPMM execution: no routing, protocol-math or
// optimizer replay helpers. Physical reserves change across all route legs.
fn original_formula(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u64,
    parts: usize,
    proposal: &[(usize, usize)],
    cost: u64,
) -> (i128, u128) {
    let fees = pools
        .iter()
        .map(|p| (p.pool_id.clone(), (p.fee_numerator as u128, p.fee_denominator as u128)))
        .collect::<BTreeMap<_, _>>();
    let mut reserves = pools
        .iter()
        .map(|p| {
            (
                p.pool_id.clone(),
                (
                    p.reserve0.to_string().parse::<u128>().unwrap(),
                    p.reserve1.to_string().parse::<u128>().unwrap(),
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut used = 0;
    let mut output = 0;
    for &(index, units) in proposal {
        let before = input as u128 * used as u128 / parts as u128;
        used += units;
        let mut amount = input as u128 * used as u128 / parts as u128 - before;
        if amount == 0 {
            return (0, 0);
        }
        for edge in &paths[index].edges {
            let (r0, r1) = reserves.get_mut(&edge.pool_id).unwrap();
            let (fee_numerator, fee_denominator) = fees[&edge.pool_id];
            let (rin, rout) = if edge.zero_for_one {
                (r0, r1)
            } else {
                (r1, r0)
            };
            let weighted = amount * (fee_denominator - fee_numerator);
            let out = weighted * *rout / (*rin * fee_denominator + weighted);
            if out == 0 {
                return (0, 0);
            }
            *rin += amount;
            *rout -= out;
            amount = out;
        }
        output += amount;
    }
    (
        output as i128 - cost as i128 * proposal.len() as i128,
        output,
    )
}
fn oracle(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u64,
    parts: usize,
    splits: usize,
    cost: u64,
) -> (i128, u128) {
    // An ordered grid is enumerated using a different loop organization:
    // choose the next path and its ending boundary, finishing at the full sum.
    let mut pending = vec![(Vec::<(usize, usize)>::new(), 0)];
    let mut best = (i128::MIN, 0);
    while let Some((prefix, used)) = pending.pop() {
        if used == parts {
            best = best.max(original_formula(pools, paths, input, parts, &prefix, cost));
            continue;
        }
        if prefix.len() == splits {
            continue;
        }
        for index in 0..paths.len() {
            if prefix.iter().any(|&(p, _)| p == index) {
                continue;
            }
            for end in used + 1..=parts {
                let mut next = prefix.clone();
                next.push((index, end - used));
                pending.push((next, end));
            }
        }
    }
    best
}

#[test]
fn three_and_four_way_splits_match_independent_integer_oracle_with_remainders_and_costs() {
    for n in [3, 4] {
        let pools = (0..n)
            .map(|i| {
                pool(
                    &format!("ac-{i}"),
                    "A",
                    "C",
                    1_000 + i * 120,
                    1_000 + i * 95,
                )
            })
            .collect::<Vec<_>>();
        let paths = candidates(&pools, 1_003, 8);
        for input in [101, 1_003] {
            for cost in [0, 7, 200] {
                let actual = optimize(&pools, &paths, input, 8, n as usize, 100_000, cost);
                assert!(actual.grid_exhaustive);
                assert!(!actual.budget_exhausted);
                let expected = oracle(&pools, &paths, input, 8, n as usize, cost);
                assert_eq!(
                    actual.allocation.net_buy_amount.to_string(),
                    expected.0.max(0).to_string()
                );
                assert_eq!(
                    actual.allocation.gross_buy_amount.to_string(),
                    expected.1.to_string()
                );
                assert_eq!(actual.allocation.sell_amount, amount(input));
                assert_eq!(actual.allocation.refund, Amount::zero());
            }
        }
    }
}

#[test]
fn three_routes_improve_over_any_two_and_share_actual_pool_post_state() {
    let pools = vec![
        pool("ab-0", "A", "B", 1_000, 1_000),
        pool("ab-1", "A", "B", 1_000, 1_000),
        pool("ab-2", "A", "B", 1_000, 1_000),
        pool("bc", "B", "C", 9_000, 9_000),
    ];
    let paths = candidates(&pools, 903, 9);
    let two = optimize(&pools, &paths, 903, 9, 2, 100_000, 0);
    let three = optimize(&pools, &paths, 903, 9, 3, 100_000, 0);
    assert!(three.allocation.gross_buy_amount > two.allocation.gross_buy_amount);
    assert_eq!(three.allocation.routes.len(), 3);
    assert_eq!(
        three.allocation.gross_buy_amount.to_string(),
        oracle(&pools, &paths, 903, 9, 3, 0).1.to_string()
    );
    let replay = evaluate_allocation(&pools, &three.allocation.routes, &Amount::zero()).unwrap();
    assert_eq!(replay.gross_buy_amount, three.allocation.gross_buy_amount);
}

#[test]
fn eight_disjoint_routes_are_solved_on_the_complete_grid_with_finite_work() {
    let pools = (0..8)
        .map(|i| pool(&format!("ac-{i}"), "A", "C", 1_000, 1_000))
        .collect::<Vec<_>>();
    let paths = candidates(&pools, 8_003, 16);
    let report = optimize(&pools, &paths, 8_003, 16, 8, 20_000, 0);
    assert!(!report.budget_exhausted);
    assert!(report.grid_exhaustive);
    assert!(report.evaluations < 300);
    assert_eq!(report.allocation.routes.len(), 8);
    assert_eq!(report.allocation.gross_buy_amount.to_string(), "3992");
    assert_eq!(report.allocation.sell_amount, amount(8_003));
    assert_eq!(
        report.allocation.gross_buy_amount,
        evaluate_allocation(&pools, &report.allocation.routes, &Amount::zero())
            .unwrap()
            .gross_buy_amount
    );
}

#[test]
fn cancellation_and_invalid_path_metadata_fail_without_panics() {
    let pools = vec![pool("ac", "A", "C", 1_000, 1_000)];
    let paths = candidates(&pools, 100, 4);
    let cancel = AtomicBool::new(true);
    let result = optimize_with_limits(
        &pools,
        &paths,
        &amount(100),
        &Amount::zero(),
        OptimizationLimits {
            parts: 4,
            max_splits: 8,
            max_evaluations: 100,
        },
        OptimizationExecution {
            budget: Some((&cancel, Instant::now() + Duration::from_secs(1))),
            funds: None,
        },
    );
    assert_eq!(result.err().unwrap().0, "BUDGET_EXHAUSTED");
    for kind in 0..3 {
        let mut path = paths[0].clone();
        if kind == 0 {
            path.tokens.clear();
        }
        if kind == 1 {
            path.tokens[0] = "FORGED".into();
        }
        if kind == 2 {
            path.edges.clear();
        }
        let routes = vec![AllocatedRoute {
            path,
            amount_in: amount(100),
            amount_out: Amount::zero(),
        }];
        assert!(evaluate_allocation(&pools, &routes, &Amount::zero()).is_err());
    }
    let duplicate = vec![pools[0].clone(), pools[0].clone()];
    let routes = vec![AllocatedRoute {
        path: paths[0].clone(),
        amount_in: amount(100),
        amount_out: Amount::zero(),
    }];
    assert_eq!(
        evaluate_allocation(&duplicate, &routes, &Amount::zero())
            .err()
            .unwrap()
            .0,
        "DUPLICATE_PHYSICAL_POOL"
    );
}

#[test]
fn shared_eight_way_scope_seeds_larger_allocations_before_pairs_spend_the_budget() {
    let mut pools = (0..8)
        .map(|i| pool(&format!("ab-{i}"), "A", "B", 1_000, 1_000))
        .collect::<Vec<_>>();
    pools.push(pool("bc", "B", "C", 90_000, 90_000));
    let paths = candidates(&pools, 8_003, 16);
    let report = optimize(&pools, &paths, 8_003, 16, 8, 1_000, 0);
    assert!(report.budget_exhausted);
    assert!(!report.grid_exhaustive);
    assert_eq!(report.evaluations, 1_000);
    assert!(report.allocation.routes.len() > 2);
    assert_eq!(report.allocation.sell_amount, amount(8_003));
    let two = optimize(&pools, &paths, 8_003, 16, 2, 1_000, 0);
    assert!(report.allocation.gross_buy_amount > two.allocation.gross_buy_amount);
    assert_eq!(
        report.allocation.gross_buy_amount,
        evaluate_allocation(&pools, &report.allocation.routes, &Amount::zero())
            .unwrap()
            .gross_buy_amount
    );
}

#[test]
fn split_size_ranking_keeps_a_small_pool_that_full_order_ranking_discards() {
    let pools = vec![
        pool("deep", "A", "C", 1_000_000, 1_000_000),
        pool("small", "A", "C", 10_000, 15_000),
        pool("medium", "A", "C", 100_000, 100_000),
    ];
    let full = candidates(&pools, 100_000, 20);
    let limited = xone_routing::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        "A",
        "C",
        &amount(100_000),
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 2,
            max_expansions: 100,
        },
    )
    .unwrap();
    assert!(limited
        .candidates
        .iter()
        .any(|p| p.edges[0].pool_id == "small"));
    assert!(limited
        .candidates
        .iter()
        .any(|p| p.edges[0].pool_id == "deep"));
    assert!(limited.budget_exhausted);
    let selected = optimize(&pools, &limited.candidates, 100_000, 20, 2, 10_000, 0);
    let reference = oracle(&pools, &full, 100_000, 20, 2, 0);
    assert_eq!(
        selected.allocation.gross_buy_amount.to_string(),
        reference.1.to_string()
    );
}

#[test]
fn exact_out_pruning_keeps_the_first_grid_shard_despite_a_better_sixteenth() {
    let reserves = [(1_000_000, 1_000_000), (110_270, 101_000), (225_400, 200_000)];
    let pools = [1, 2, 3]
        .into_iter()
        .zip(reserves)
        .map(|(id, (x, y))| bound_pool(id, x, y))
        .collect::<Vec<_>>();
    let graph = Graph::build(&pools).unwrap();
    for target in [100_000, 100_001] {
        // Independently enumerate the payment for every ordered pair and
        // each cumulative grid boundary, including both single routes.
        let payment = |i: usize, quantity: u64| {
            let (x, y) = reserves[i];
            (1000 * x * quantity).div_ceil(997 * (y - quantity))
        };
        let mut best = u64::MAX;
        for i in 0..3 {
            for j in 0..3 {
                if i != j {
                    for part in 0..=20 {
                        let q = target * part / 20;
                        best = best.min(payment(i, q) + payment(j, target - q));
                    }
                }
            }
        }
        assert_eq!(best, 111_050 + (target - 100_000));
        let output = amount(target);
        let limited = xone_routing::exact_out::search(
            &graph, &pools, SELL, BUY, &output,
            Budget { split_parts: 20, max_hops: 1, max_candidates: 2, max_expansions: 100 },
            xone_routing::SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        ).unwrap();
        let selected = xone_optimizer::exact_out::optimize_with_limits(
            &pools, &limited.candidates, &output, &amount(1_000_000),
            OptimizationLimits { parts: 20, max_splits: 2, max_evaluations: 10_000 },
            OptimizationExecution { budget: None, funds: None },
        ).unwrap();
        assert_eq!(selected.allocation.required_input, amount(best), "target={target}, probes={}, dropped={}, retained={:?}",
                   limited.evaluations, limited.candidate_limit_dropped, limited.candidates);
        assert_eq!(limited.candidate_limit_dropped, 1);
        assert!(limited.evaluations <= 100);
        for expected in &pools[..2] {
            assert!(limited.candidates.iter().any(|p| p.edges[0].pool_id == expected.pool_id));
        }
    }
}

#[test]
fn one_evaluation_can_verify_a_balanced_split_of_partial_routes() {
    let first: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    let mut second = first.clone();
    second.pool_id = "0x0606060606060606060606060606060606060606".into();
    let pools = vec![first, second];
    let input: Amount = "60000000".parse().unwrap();
    let paths = xone_routing::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        &pools[0].token0,
        &pools[0].token1,
        &input,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 8,
            max_expansions: 100,
        },
    )
    .unwrap()
    .candidates;
    let limited = optimize_with_limits(
        &pools,
        &paths,
        &input,
        &Amount::zero(),
        OptimizationLimits {
            parts: 20,
            max_splits: 2,
            max_evaluations: 1,
        },
        OptimizationExecution {
            budget: None,
            funds: None,
        },
    )
    .unwrap();
    assert_eq!(limited.evaluations, 1);
    assert_eq!(limited.allocation.routes.len(), 2);
    assert_eq!(limited.allocation.sell_amount, input);
    assert_eq!(limited.allocation.route_amounts.len(), 2);
    for (trace, route) in limited.allocation.route_amounts.iter().zip(&limited.allocation.routes) {
        assert_eq!(trace.amounts, [route.amount_in.clone(), route.amount_out.clone()]);
        assert_eq!(trace.amount_units, ["token-atom", "token-atom"]);
    }
    assert!(limited.budget_exhausted && !limited.grid_exhaustive);
    let complete = optimize_with_limits(
        &pools,
        &paths,
        &input,
        &Amount::zero(),
        OptimizationLimits {
            parts: 20,
            max_splits: 2,
            max_evaluations: 1_000,
        },
        OptimizationExecution {
            budget: None,
            funds: None,
        },
    )
    .unwrap();
    assert_eq!(complete.allocation.routes.len(), 2);
    assert!(complete.grid_exhaustive);
}

fn run_signed_grid_cases(kind: u8) {
    for i in 0..50u64 {
        let x = 100 + i * 3;
        let y = 100 + i * 5;
        let pools = [bound_pool(1, x, y), bound_pool(2, x + 7, y + 11)];
        let input = 100;
        let paths = candidates_for_pair(&pools, SELL, BUY, input, 2);
        assert!(paths.len() >= 2, "case {i} has {} paths", paths.len());
        let single_gross = original_formula(&pools, &paths, input, 2, &[(0, 2)], 0).1;
        let split_gross = original_formula(&pools, &paths, input, 2, &[(0, 1), (1, 1)], 0).1;
        let cost = match kind {
            0 => single_gross.max(split_gross) as u64 + 1,
            1 => single_gross.max(split_gross) as u64,
            2 => (1..=single_gross.max(split_gross) as u64)
                .find(|cost| {
                    let single = single_gross as i128 - *cost as i128;
                    let split = split_gross as i128 - *cost as i128 * 2;
                    (single > 0 && split < 0) || (single < 0 && split > 0)
                })
                .expect("cross-zero cost"),
            3 => {
                assert!(split_gross >= single_gross, "case {i} cannot form an equal-net cost");
                (split_gross - single_gross) as u64
            }
            _ => unreachable!(),
        };
        let single_net = single_gross as i128 - cost as i128;
        let split_net = split_gross as i128 - cost as i128 * 2;
        if kind == 2 {
            assert!(single_net > 0 && split_net < 0 || single_net < 0 && split_net > 0);
        }
        if kind == 3 {
            assert_eq!(single_net, split_net);
        }
        let expected = oracle(&pools, &paths, input, 2, 2, cost);
        let complete = xone_optimizer::optimize(
            &pools, &paths, &amount(input), 2, 2, &amount(cost),
        )
        .unwrap();
        let restricted = optimize(&pools, &paths, input, 2, 2, 128, cost);
        for actual in [complete, restricted.allocation] {
            assert_eq!(actual.gross_buy_amount.to_string(), expected.1.to_string(), "case {i}, kind {kind}");
            assert_eq!(actual.net_buy_amount.to_string(), expected.0.max(0).to_string(), "case {i}, kind {kind}");
        }
    }
}

#[test]
fn signed_grid_oracle_all_negative_cases() {
    run_signed_grid_cases(0);
}

#[test]
fn signed_grid_oracle_exact_zero_cases() {
    run_signed_grid_cases(1);
}

#[test]
fn signed_grid_oracle_cross_zero_cases() {
    run_signed_grid_cases(2);
}

#[test]
fn signed_grid_oracle_equal_signed_net_cases() {
    run_signed_grid_cases(3);
}

#[test]
fn zero_activation_cost_matches_independent_baseline_for_500_graphs() {
    let mut state = 0x9e3779b97f4a7c15u64;
    for case in 0..500 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let x0 = 300 + (state % 2_000);
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let y0 = 300 + (state % 2_000);
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let x1 = 300 + (state % 2_000);
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let y1 = 300 + (state % 2_000);
        let pools = [bound_pool(1, x0, y0), bound_pool(2, x1, y1)];
        let input = 10 + (case % 120) as u64;
        let paths = candidates_for_pair(&pools, SELL, BUY, input, 4);
        let expected = oracle(&pools, &paths, input, 4, 2, 0);
        let actual = optimize(&pools, &paths, input, 4, 2, 100_000, 0);
        assert_eq!(actual.allocation.gross_buy_amount.to_string(), expected.1.to_string(), "case {case}");
        assert_eq!(actual.allocation.net_buy_amount.to_string(), expected.0.to_string(), "case {case}");
    }
}

fn exhaustive_signed_scores(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u64,
    parts: usize,
    splits: usize,
    cost: u64,
) -> Vec<(i128, u128, usize)> {
    let mut pending = vec![(Vec::<(usize, usize)>::new(), 0)];
    let mut scores = Vec::new();
    while let Some((prefix, used)) = pending.pop() {
        if used == parts {
            let (_, gross) = original_formula(pools, paths, input, parts, &prefix, 0);
            let net = gross as i128 - cost as i128 * prefix.len() as i128;
            scores.push((net, gross, prefix.len()));
            continue;
        }
        if prefix.len() == splits {
            continue;
        }
        for index in 0..paths.len() {
            if prefix.iter().any(|&(path, _)| path == index) {
                continue;
            }
            for end in used + 1..=parts {
                let mut next = prefix.clone();
                next.push((index, end - used));
                pending.push((next, end));
            }
        }
    }
    scores
}

fn exhaustive_capacity_scores(
    pools: &[Pool],
    input: u64,
    parts: usize,
    splits: usize,
    cost: u64,
) -> Vec<(i128, u128, usize)> {
    let reserves = pools
        .iter()
        .map(|pool| pool.reserve0.to_string().parse::<u128>().unwrap())
        .collect::<Vec<_>>();
    let outputs = pools
        .iter()
        .map(|pool| pool.reserve1.to_string().parse::<u128>().unwrap())
        .collect::<Vec<_>>();
    let mut pending = vec![(Vec::<(usize, usize)>::new(), 0)];
    let mut scores = Vec::new();
    while let Some((prefix, used)) = pending.pop() {
        if used == parts {
            let mut output = 0u128;
            let mut state = reserves.clone();
            let mut feasible = true;
            let mut consumed = 0u128;
            for &(index, units) in &prefix {
                let before = input as u128 * consumed / parts as u128;
                consumed += units as u128;
                let assigned = input as u128 * consumed / parts as u128 - before;
                if assigned == 0 || assigned > (1u128 << 112) - state[index] {
                    feasible = false;
                    break;
                }
                let weighted = BigUint::from(assigned * 997u128);
                let out = (&weighted * BigUint::from(outputs[index]))
                    / (BigUint::from(state[index]) * 1000u16 + &weighted);
                let out = out.to_u128().unwrap();
                state[index] += assigned;
                output += out;
            }
            if feasible {
                scores.push((output as i128 - cost as i128 * prefix.len() as i128, output, prefix.len()));
            }
            continue;
        }
        if prefix.len() == splits { continue; }
        for index in 0..pools.len() {
            if prefix.iter().any(|&(path, _)| path == index) { continue; }
            for end in used + 1..=parts {
                let mut next = prefix.clone();
                next.push((index, end - used));
                pending.push((next, end));
            }
        }
    }
    scores
}

fn signed_score_order(left: &(i128, u128, usize), right: &(i128, u128, usize)) -> std::cmp::Ordering {
    left.0
        .cmp(&right.0)
        .then_with(|| left.1.cmp(&right.1))
        .then_with(|| right.2.cmp(&left.2))
}

fn capacity_feasible(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u64,
    parts: usize,
    proposal: &[(usize, usize)],
) -> bool {
    let max_reserve = 1u128 << 112;
    let mut consumed = 0u128;
    for &(index, units) in proposal {
        let before = input as u128 * consumed / parts as u128;
        consumed += units as u128;
        let assigned = input as u128 * consumed / parts as u128 - before;
        let pool_index = pools
            .iter()
            .position(|pool| pool.pool_id == paths[index].edges[0].pool_id)
            .unwrap();
        let reserve0 = pools[pool_index].reserve0.to_string().parse::<u128>().unwrap();
        let capacity = max_reserve - 1 - reserve0;
        if assigned == 0 || assigned > capacity {
            return false;
        }
    }
    true
}

fn capacity_formula(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u64,
    parts: usize,
    proposal: &[(usize, usize)],
    cost: u64,
) -> (i128, u128) {
    let fees = pools
        .iter()
        .map(|p| (p.pool_id.clone(), (p.fee_numerator as u128, p.fee_denominator as u128)))
        .collect::<BTreeMap<_, _>>();
    let mut reserves = pools
        .iter()
        .map(|p| (p.pool_id.clone(), (p.reserve0.0.clone(), p.reserve1.0.clone())))
        .collect::<BTreeMap<_, _>>();
    let mut used = 0;
    let mut output = BigUint::zero();
    for &(index, units) in proposal {
        let before = input as u128 * used as u128 / parts as u128;
        used += units;
        let mut amount = input as u128 * used as u128 / parts as u128 - before;
        if amount == 0 {
            return (0, 0);
        }
        for edge in &paths[index].edges {
            let (r0, r1) = reserves.get_mut(&edge.pool_id).unwrap();
            let (fee_numerator, fee_denominator) = fees[&edge.pool_id];
            let (rin, rout) = if edge.zero_for_one { (r0, r1) } else { (r1, r0) };
            let weighted = BigUint::from(amount) * (fee_denominator - fee_numerator);
            let out = (&weighted * &*rout) / (&*rin * fee_denominator + &weighted);
            if out.is_zero() {
                return (0, 0);
            }
            *rin += BigUint::from(amount);
            *rout -= &out;
            amount = out.to_u128().unwrap();
        }
        output += BigUint::from(amount);
    }
    let output = output.to_u128().unwrap();
    (output as i128 - cost as i128 * proposal.len() as i128, output)
}

fn signed_beam_baseline(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u64,
    parts: usize,
    max_splits: usize,
    cost: u64,
) -> Option<i128> {
    let mut best = None;
    for splits in max_splits..=max_splits {
        let mut beam = vec![(Vec::<(usize, usize)>::new(), 0i128)];
        for depth in 0..splits {
            let used = parts * depth / splits;
            let units = parts * (depth + 1) / splits - used;
            let mut next = Vec::new();
            for (prefix, _) in &beam {
                for index in 0..paths.len() {
                    if prefix.iter().any(|&(path, _)| path == index) {
                        continue;
                    }
                    let mut proposal = prefix.clone();
                    proposal.push((index, units));
                    if !capacity_feasible(pools, paths, input, parts, &proposal) {
                        continue;
                    }
                    let (signed, _) = capacity_formula(pools, paths, input, parts, &proposal, cost);
                    if depth + 1 == splits {
                        best = Some(best.map_or(signed, |old: i128| old.max(signed)));
                    } else {
                        next.push((proposal, signed));
                    }
                }
            }
            next.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
            next.truncate(8);
            beam = next;
            if beam.is_empty() {
                break;
            }
        }
    }
    best
}

#[test]
fn multi_pool_signed_grid_matrix_covers_route_counts_and_signs() {
    let mut counts = [[0usize; 3]; 3];
    let mut missing = 0usize;
    for i in 0..50u64 {
        let scale = 8_000 + i * 37;
        let input = 800 + i;
        let pools = (0..3)
            .map(|index| bound_pool(index + 1, scale, scale + index as u64 * 11))
            .collect::<Vec<_>>();
        let parts = 8;
        let paths = candidates_for_pair(&pools, SELL, BUY, input, parts);
        for target_legs in [1, 2, 3] {
            let signs = if target_legs == 1 { [-1i8, 0, 1].as_slice() } else { [0i8, 1].as_slice() };
            for &target_sign in signs {
                let mut candidate_costs = vec![0, 1, 10, 50, 100, 200, 500, 1_000];
                candidate_costs.extend(0..=40);
                if target_legs == 1 {
                    if let Some(gross) = exhaustive_signed_scores(&pools, &paths, input, parts, 3, 0)
                        .iter().filter(|score| score.2 == 1).map(|score| score.1).max()
                    {
                        candidate_costs.extend([gross as u64, gross as u64 + 1]);
                    }
                }
                let Some((cost, expected)) = candidate_costs.into_iter()
                    .find_map(|cost| {
                        let scores = exhaustive_signed_scores(&pools, &paths, input, parts, 3, cost);
                        let expected = *scores.iter().max_by(|left, right| signed_score_order(left, right))?;
                        let sign = expected.0.signum() as i8;
                        (expected.2 == target_legs && sign == target_sign).then_some((cost, expected))
                    }) else { missing += 1; continue };
            let sign = if expected.0 < 0 { 0 } else if expected.0 == 0 { 1 } else { 2 };
            if counts[target_legs - 1][sign] > 0 {
                counts[target_legs - 1][sign] += 1;
                continue;
            }
            let actual = optimize(&pools, &paths, input, parts, 3, 100_000, cost);
            assert_eq!(actual.allocation.gross_buy_amount.to_string(), expected.1.to_string());
            assert_eq!(actual.allocation.net_buy_amount.to_string(), expected.0.max(0).to_string());
            assert_eq!(actual.allocation.routes.len(), expected.2);
                counts[target_legs - 1][sign] += 1;
            }
        }
    }
    eprintln!("signed_grid_matrix missing={missing} counts={counts:?}");
    assert!(missing <= 100);
    assert!(counts[0].iter().sum::<usize>() >= 50);
    assert!(counts[1].iter().sum::<usize>() >= 30);
    assert!(counts[2].iter().sum::<usize>() >= 30);
    assert!(counts[0].iter().all(|count| *count >= 1));
    assert_eq!(counts[1][0], 0);
    assert_eq!(counts[2][0], 0);
}

#[test]
fn capacity_limited_grid_has_negative_two_leg_signed_winner() {
    let mut seed = 0x517cc1b727220a95u64;
    let mut seen = [BTreeSet::new(), BTreeSet::new()];
    let mut attempts = 0usize;
    let mut rejected = 0usize;
    while seen.iter().any(|set| set.len() < 30) {
        attempts += 1;
        assert!(attempts <= 2_000, "capacity samples exhausted: seen={:?} rejected={rejected}", seen.iter().map(BTreeSet::len).collect::<Vec<_>>());
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let count = if seed & 1 == 0 { 3 } else { 4 };
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let parts = 8;
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let base = 90 + seed % 80;
        let input = base * parts as u64;
        let high = 100;
        let low = 50;
        let caps_units = if count == 3 { [parts / 4, parts / 4, parts - parts / 4] .to_vec() } else { [parts / 4, parts / 4, parts / 4, parts - parts / 4].to_vec() };
        let rates = if count == 3 { vec![high, high, low] } else { vec![high, high, high, low] };
        let key = (input, parts, caps_units.clone(), rates.clone());
        let slot = count - 3;
        if seen[slot].contains(&key) { continue; }
        let pools = caps_units.iter().zip(&rates).enumerate().map(|(index, (&units, &rate))| {
            capacity_pool_rate(index as u8 + 1, units as u64 * base, rate)
        }).collect::<Vec<_>>();
        let paths = direct_paths(&pools, input);
        let gross_scores = exhaustive_capacity_scores(&pools, input, parts, count, 0);
        let Some(best_two) = gross_scores.iter().filter(|score| score.2 == 2).max_by(|left, right| left.1.cmp(&right.1)).copied() else { rejected += 1; continue };
        let Some(max_three) = gross_scores.iter().filter(|score| score.2 == 3).map(|score| score.1).max() else { rejected += 1; continue };
        if max_three <= best_two.1 { rejected += 1; continue; }
        let cost = (max_three - best_two.1 + 1).max(best_two.1 / 2 + 1) as u64;
        let scores = exhaustive_capacity_scores(&pools, input, parts, count, cost);
        let expected = *scores.iter().max_by(|left, right| signed_score_order(left, right)).unwrap();
        if expected.2 != 2 || expected.0 >= 0 || scores.iter().any(|score| score.0 >= 0) { rejected += 1; continue; }
        seen[slot].insert(key);
        let result = optimize_with_limits(&pools, &paths, &amount(input), &amount(cost), OptimizationLimits { parts, max_splits: count, max_evaluations: 10_000 }, OptimizationExecution { budget: None, funds: None }).unwrap();
        assert!(result.used_independent_grid && result.grid_exhaustive);
        assert_eq!(result.allocation.routes.len(), 2);
        assert_eq!(result.allocation.gross_buy_amount, Amount::checked(expected.1.into()).unwrap());
        assert_eq!(result.allocation.net_buy_amount, Amount::zero());
    }
    assert!(attempts <= 2_000);
    assert!(rejected < attempts);
    eprintln!("capacity_samples attempts={attempts} rejected={rejected} three_pool={} four_pool={}", seen[0].len(), seen[1].len());
    assert!(seen[0].len() >= 30);
    assert!(seen[1].len() >= 30);
}

#[test]
fn capacity_limited_restricted_search_uses_signed_beam_baseline() {
    let mut seed = 0x243f6a8885a308d3u64;
    let mut seen_inputs = BTreeSet::new();
    let mut attempts = 0usize;
    let mut budget_raised = 0usize;
    let mut failures = 0usize;
    let mut first_failure = None;
    while seen_inputs.len() < 100 {
        attempts += 1;
        assert!(attempts <= 2_000, "restricted samples exhausted: unique={}", seen_inputs.len());
        let next = |seed: &mut u64, limit: u64| {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            *seed % limit
        };
        let count = 10 + next(&mut seed, 5) as usize;
        let parts = [6usize, 8, 9][next(&mut seed, 3) as usize];
        let splits = 3 + next(&mut seed, 2) as usize;
        let base = 90 + next(&mut seed, 200);
        let input = base * parts as u64;
        let mut rates = (0..count).map(|_| 20 + next(&mut seed, 80)).collect::<Vec<_>>();
        if next(&mut seed, 2) == 0 {
            rates.sort();
        }
        let cost = [input, input * 3, input / 3][next(&mut seed, 3) as usize];
        let requested_evaluations = [40usize, 80, 150, 300, 700][next(&mut seed, 5) as usize];
        // The low requested budgets are counted, then raised so every retained
        // sample has enough work to finish the independent beam.
        if requested_evaluations < 500 {
            budget_raised += 1;
        }
        let evaluations = requested_evaluations.max(500);
        if !seen_inputs.insert(input) {
            continue;
        }
        let capacity = (parts + 2) / 3;
        let pools = rates
            .iter()
            .enumerate()
            .map(|(index, &rate)| capacity_pool_rate(index as u8 + 1, base * capacity as u64, rate))
            .collect::<Vec<_>>();
        let paths = direct_paths(&pools, input);
        let baseline = signed_beam_baseline(&pools, &paths, input, parts, splits, cost)
            .expect("at least one capacity-feasible beam completion");
        let result = optimize_with_limits(
            &pools,
            &paths,
            &amount(input),
            &amount(cost),
            OptimizationLimits { parts, max_splits: splits, max_evaluations: evaluations },
            OptimizationExecution { budget: None, funds: None },
        )
        .unwrap();
        assert!(!result.used_independent_grid, "sample unexpectedly used independent grid: input={input}");
        let gross = result.allocation.gross_buy_amount.to_string().parse::<i128>().unwrap();
        let actual = gross - cost as i128 * result.allocation.routes.len() as i128;
        if actual < baseline {
            failures += 1;
            if first_failure.is_none() {
                first_failure = Some(format!(
                    "input={input} count={count} parts={parts} splits={splits} cost={cost} evaluations={evaluations} actual={actual} baseline={baseline} routes={}",
                    result.allocation.routes.len()
                ));
            }
        }
    }
    eprintln!(
        "restricted_signed_beam samples={} budget_raised={} failures={} first_failure={first_failure:?}",
        seen_inputs.len(), budget_raised, failures
    );
    assert_eq!(seen_inputs.len(), 100);
    assert!(budget_raised <= 95, "too many samples needed the evaluation floor: {budget_raised}");
    assert_eq!(failures, 0, "signed beam baseline failure: {first_failure:?}");
}

#[test]
fn multi_pool_shape_matrix_uses_three_and_four_pools_and_multiple_parts() {
    for case in 0..150u64 {
        let pool_count = if case % 2 == 0 { 3 } else { 4 };
        let parts = match case % 3 { 0 => 4, 1 => 6, _ => 8 };
        let input = 120 + case;
        let pools = (0..pool_count)
            .map(|index| {
                bound_pool(
                    index as u8 + 1,
                    3_000 + case * 17 + index as u64 * 13,
                    3_200 + case * 19 + index as u64 * 11,
                )
            })
            .collect::<Vec<_>>();
        let paths = candidates_for_pair(&pools, SELL, BUY, input, parts);
        let expected = exhaustive_signed_scores(&pools, &paths, input, parts, pool_count, 0)
            .into_iter()
            .max_by(signed_score_order)
            .unwrap();
        let actual = optimize(&pools, &paths, input, parts, pool_count, 100_000, 0);
        assert_eq!(actual.allocation.gross_buy_amount.to_string(), expected.1.to_string());
        assert_eq!(actual.allocation.net_buy_amount.to_string(), expected.0.to_string());
        assert_eq!(actual.allocation.routes.len(), expected.2);
    }
}
