use num_bigint::BigUint;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use xone_domain::{err, protocols::V2State, Amount, Pool, Snapshot};
use xone_optimizer::cost_scoring::{CandidateChecks, CandidateCost};
use xone_optimizer::{Allocation, OptimizationExecution, OptimizationLimits, RefinementExecution};
use xone_routing::{Budget, Graph, PathQuote};

fn amount(n: u128) -> Amount {
    Amount::checked(n.into()).unwrap()
}
fn limits(parts: usize, splits: usize, evaluations: usize) -> OptimizationLimits {
    OptimizationLimits {
        parts,
        max_splits: splits,
        max_evaluations: evaluations,
    }
}
fn pool(id: &str, from: &str, to: &str, x: u128, y: u128) -> Pool {
    let mut p =
        serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap()
            .pools[0]
            .clone();
    p.pool_id = id.into();
    p.token0 = from.into();
    p.token1 = to.into();
    p.reserve0 = amount(x);
    p.reserve1 = amount(y);
    p
}

const SELL: &str = "0x0000000000000000000000000000000000000011";
const BUY: &str = "0x0000000000000000000000000000000000000022";

fn bound_pool(id: u8, x: u128, y: u128) -> Pool {
    let mut p = pool(&format!("0x{id:040x}"), SELL, BUY, x, y);
    p.v2 = Some(V2State {
        swap: None,
        factory: format!("0x{}", "44".repeat(20)),
        code_sha256: "aa".repeat(32),
    });
    p
}
fn paths(pools: &[Pool], input: u128, parts: usize) -> Vec<PathQuote> {
    paths_for_pair(pools, "A", "C", input, parts)
}
fn paths_for_pair(
    pools: &[Pool],
    sell: &str,
    buy: &str,
    input: u128,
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
fn execution() -> OptimizationExecution<'static> {
    OptimizationExecution {
        budget: None,
        funds: None,
    }
}

#[test]
fn zero_fee_bound_skip_is_distinct_from_pricing_and_execution_rejection() {
    let pools = [bound_pool(1, 1000, 3000), bound_pool(2, 1000, 2000)];
    let input = amount(100);
    let paths = paths_for_pair(&pools, SELL, BUY, 100, 1);
    let first = &pools[0].pool_id;
    let priced = xone_optimizer::optimize_with_candidate_checks(
        &pools,
        &paths,
        &input,
        limits(1, 1, 16),
        RefinementExecution {
            execution: execution(),
            refine_until: Instant::now() + Duration::from_secs(10),
        },
        &mut |plan| {
            Ok(if &plan.routes[0].path.edges[0].pool_id == first {
                CandidateCost::Priced(amount(1))
            } else {
                CandidateCost::ZeroFeeBoundDominated
            })
        },
    )
    .unwrap();
    assert_eq!(
        &priced.optimization.allocation.routes[0].path.edges[0].pool_id,
        first
    );
    assert_eq!(priced.ranking.evaluated_candidates, 2);
    assert_eq!(priced.ranking.priced_candidates, 1);
    assert_eq!(priced.ranking.zero_fee_dominated_candidates, 1);
    assert_eq!(priced.ranking.execution_rejected_candidates, 0);
    assert_eq!(priced.ranking.unavailable_candidates, 0);
    assert!(priced.ranking.cost_adjustment_applied);
}

#[test]
fn one_replay_uses_complete_fee_probe_or_falls_back_to_gross_in_both_directions() {
    let pools = [
        bound_pool(1, 1_000_000, 1_000_000),
        bound_pool(2, 1_000_000, 999_000),
        bound_pool(3, 1_000_000, 900_000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let order = amount(10_000);
    let cap = amount(12_000);
    let budget = Budget {
        split_parts: 1,
        max_hops: 1,
        max_candidates: 2,
        max_expansions: 32,
    };
    let runtime = || xone_routing::SearchExecution {
        max_pools_per_hop: None,
        control: None,
        funds: None,
    };
    let cutoff = Instant::now() + Duration::from_secs(10);
    let refine = || RefinementExecution {
        execution: execution(),
        refine_until: cutoff,
    };
    let fee = |id: &str| amount(if id == pools[0].pool_id { 100 } else { 1 });
    for priced in [true, false] {
        let forward = xone_routing::search_with_candidate_costs(
            &graph,
            &pools,
            (SELL, BUY),
            &order,
            budget,
            runtime(),
            cutoff,
            |_| None,
            &mut |batch| {
                assert_eq!(batch.len(), 3);
                Ok(priced.then(|| batch.iter().map(|p| fee(&p.edges[0].pool_id)).collect()))
            },
        )
        .unwrap();
        let reverse = xone_routing::exact_out::search_with_candidate_costs(
            &graph,
            &pools,
            (SELL, BUY),
            (&order, &cap),
            budget,
            runtime(),
            cutoff,
            |_| None,
            &mut |batch| {
                assert_eq!(batch.len(), 3);
                Ok(priced.then(|| batch.iter().map(|p| fee(&p.edges[0].pool_id)).collect()))
            },
        )
        .unwrap();
        assert_eq!(forward.priced_seed.is_some(), priced);
        assert_eq!(reverse.priced_seed.is_some(), priced);
        assert_eq!((forward.candidates.len(), reverse.candidates.len()), (2, 2));
        let buy = xone_optimizer::optimize_with_budgeted_candidate_checks(
            &pools,
            &forward.candidates,
            &order,
            limits(1, 1, 1),
            refine(),
            CandidateChecks {
                priced_seed: forward.priced_seed,
                max_plans: Some(8),
                evaluate: &mut |plan| {
                    Ok(CandidateCost::Priced(fee(
                        &plan.routes[0].path.edges[0].pool_id
                    )))
                },
            },
        )
        .unwrap();
        let sell = xone_optimizer::exact_out::optimize_with_budgeted_candidate_checks(
            &pools,
            &reverse.candidates,
            &order,
            &cap,
            limits(1, 1, 1),
            refine(),
            CandidateChecks {
                priced_seed: reverse.priced_seed,
                max_plans: Some(8),
                evaluate: &mut |plan| {
                    Ok(CandidateCost::Priced(fee(&plan.routes[0].edges[0].pool_id)))
                },
            },
        )
        .unwrap();
        // V2 gross amounts differ by ten atoms, execution fees by 99.
        assert_eq!(
            buy.optimization.allocation.gross_buy_amount,
            amount(if priced { 9861 } else { 9871 })
        );
        assert_eq!(
            sell.optimization.allocation.required_input,
            amount(if priced { 10142 } else { 10132 })
        );
        assert_eq!(
            buy.ranking.signed_objective_token_units.as_deref(),
            Some(if priced { "9860" } else { "9771" })
        );
        assert_eq!(
            sell.ranking.signed_objective_token_units.as_deref(),
            Some(if priced { "10143" } else { "10232" })
        );
        assert_eq!(
            (buy.optimization.evaluations, sell.optimization.evaluations),
            (1, 1)
        );
        assert!(buy.optimization.allocation_limit_hit && sell.optimization.allocation_limit_hit);
    }
}

#[test]
fn final_limit_priced_search_switches_at_the_direct_route_break_even() {
    check_direct_break_even(2, 2, 32, false, &[2, 1]);
}

#[test]
fn fee_seed_compares_direct_at_break_even_with_three_retained_routes() {
    check_direct_break_even(3, 2, 32, false, &[2, 1]);
}

#[test]
fn fee_seed_compares_direct_when_math_budget_binds_before_fee_budget() {
    check_direct_break_even(3, 3, 2, false, &[2, 1]);
}

#[test]
fn fee_seed_preserves_gross_leader_and_ample_budget_order() {
    check_direct_break_even(3, 1, 32, false, &[2]);
    check_direct_break_even(3, 3, 32, false, &[2, 2, 1]);
}

#[test]
fn fee_seed_skips_partial_input_and_unfundable_output_probes() {
    check_direct_break_even(3, 2, 32, true, &[2, 2]);
}

fn check_direct_break_even(
    max_candidates: usize,
    max_plans: usize,
    max_evaluations: usize,
    restrict_direct: bool,
    expected_order: &[usize],
) {
    let mut pools = vec![bound_pool(1, 1_000_000, 1_000_000)];
    for i in 0..2u8 {
        let middle = format!("0x{:040x}", 0x12 + i);
        let mut first = bound_pool(2 + 2 * i, 1_000_000, 1_000_000);
        first.token1 = middle.clone();
        let mut last = bound_pool(3 + 2 * i, 1_000_000, 1_017_000 + 1000 * u128::from(i));
        last.token0 = middle;
        pools.extend([first, last]);
    }
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        max_hops: 2,
        max_candidates,
        split_parts: 1,
        max_expansions: 128,
    };
    let order = amount(10_000);
    let cap = amount(if restrict_direct { 10_100 } else { 11_000 });
    let mut forward = xone_routing::search(&graph, &pools, SELL, BUY, &order, budget).unwrap();
    if restrict_direct {
        let direct = forward
            .candidates
            .iter_mut()
            .find(|path| path.edges.len() == 1)
            .unwrap();
        *direct = paths_for_pair(&pools[..1], SELL, BUY, 5000, 1).remove(0);
    }
    let reverse = xone_routing::exact_out::search(
        &graph,
        &pools,
        SELL,
        BUY,
        &order,
        budget,
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap();
    assert_eq!(forward.candidate_limit_dropped, 3 - max_candidates);
    assert_eq!(reverse.candidate_limit_dropped, 3 - max_candidates);
    let refine = || RefinementExecution {
        execution: execution(),
        refine_until: Instant::now() + Duration::from_secs(10),
    };

    // Direct and best two-hop gross amounts from the V2 integer formulas:
    // 9,871 vs 9,920 out and 10,132 vs 10,082 in. Move the extra hop's
    // cost one atom below and above the respective break-even points.
    for (extra_in, extra_out, direct_wins) in [(48, 49, false), (50, 51, true)] {
        let hops = if direct_wins && expected_order.contains(&1) {
            1
        } else {
            2
        };
        let fee = |seen: &mut Vec<usize>, count: usize, premium: u128| {
            if seen.len() >= max_plans {
                return Ok(CandidateCost::BudgetExhausted);
            }
            seen.push(count);
            Ok(CandidateCost::Priced(amount(
                10 + if count == 1 { 0 } else { premium },
            )))
        };
        let mut buy_order = Vec::new();
        let mut sell_order = Vec::new();
        let buy = xone_optimizer::optimize_with_budgeted_candidate_checks(
            &pools,
            &forward.candidates,
            &order,
            limits(1, 1, max_evaluations),
            refine(),
            CandidateChecks {
                priced_seed: None,
                max_plans: Some(max_plans),
                evaluate: &mut |plan| fee(&mut buy_order, plan.routes[0].path.edges.len(), extra_in),
            },
        )
        .unwrap();
        let sell = xone_optimizer::exact_out::optimize_with_budgeted_candidate_checks(
            &pools,
            &reverse.candidates,
            &order,
            &cap,
            limits(1, 1, max_evaluations),
            refine(),
            CandidateChecks {
                priced_seed: None,
                max_plans: Some(max_plans),
                evaluate: &mut |plan| fee(&mut sell_order, plan.routes[0].edges.len(), extra_out),
            },
        )
        .unwrap();
        assert_eq!(buy_order, expected_order);
        assert_eq!(sell_order, expected_order);
        for ranking in [&buy.ranking, &sell.ranking] {
            assert!(ranking.cost_adjustment_applied);
            assert_eq!(ranking.priced_candidates, max_plans.min(max_evaluations));
        }
        let receipt = &buy.optimization.allocation;
        let payment = &sell.optimization.allocation;
        assert_eq!(receipt.routes[0].path.edges.len(), hops);
        assert_eq!(payment.routes[0].edges.len(), hops);
        assert_eq!(
            receipt.gross_buy_amount,
            amount(if hops == 1 { 9871 } else { 9920 })
        );
        assert_eq!(
            payment.required_input,
            amount(if hops == 1 { 10132 } else { 10082 })
        );
        assert_eq!(
            buy.ranking.signed_objective_token_units,
            Some(if hops == 1 { 9861 } else { 9910 - extra_in }.to_string())
        );
        assert_eq!(
            sell.ranking.signed_objective_token_units,
            Some(if hops == 1 { 10142 } else { 10092 + extra_out }.to_string())
        );
    }
}

#[test]
fn whole_direct_pricing_matches_all_four_routes_despite_a_better_shard_rate() {
    let mut pools = vec![
        bound_pool(1, 1_000_000, 1_000_000),
        bound_pool(2, 100_000, 103_000),
    ];
    pools[1].v2.as_mut().unwrap().factory = format!("0x{}", "55".repeat(20));
    for i in 0..2u8 {
        let middle = format!("0x{:040x}", 0x12 + i);
        let mut first = bound_pool(3 + 2 * i, 1_000_000, 1_000_000);
        first.token1 = middle.clone();
        let mut last = bound_pool(4 + 2 * i, 1_000_000, 1_049_000 + 1000 * u128::from(i));
        last.token0 = middle;
        pools.extend([first, last]);
    }
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        max_hops: 2,
        max_candidates: 3,
        split_parts: 4,
        max_expansions: 256,
    };
    let search = || xone_routing::SearchExecution {
        max_pools_per_hop: None,
        control: None,
        funds: None,
    };
    let order = amount(10_000);
    let cap = amount(11_000);
    let cutoff = Instant::now() + Duration::from_secs(10);
    let forward = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &order,
        budget,
        search(),
        cutoff,
    )
    .unwrap();
    let reverse = xone_routing::exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&order, &cap),
        budget,
        search(),
        cutoff,
    )
    .unwrap();
    assert_eq!(forward.candidate_limit_dropped, 1);
    assert_eq!(reverse.candidate_limit_dropped, 1);

    // All routes are disjoint. Replay the unpruned grid in both directions,
    // charging each swap once and rounding up at each ExactOut hop.
    let routes = [&[0usize][..], &[1], &[2, 3], &[4, 5]];
    let output = |n: u128, &i: &usize| {
        n * 997 * number(&pools[i].reserve1) / (1000 * number(&pools[i].reserve0) + n * 997)
    };
    let input = |n: u128, &i: &usize| {
        1000 * n * number(&pools[i].reserve0) / ((number(&pools[i].reserve1) - n) * 997) + 1
    };
    assert!(output(2500, &1) > output(2500, &0) && output(10_000, &1) < output(10_000, &0));
    assert!(input(2500, &1) < input(2500, &0) && input(10_000, &1) > input(10_000, &0));
    let refine = || RefinementExecution {
        execution: execution(),
        refine_until: cutoff,
    };
    for (fee, winner) in [(200u128, 3), (500, 0)] {
        let mut best_out = 0;
        let mut least_in = u128::MAX;
        for proposal in grid(4, 4, 2) {
            let (mut sold, mut bought, mut cost) = (0, 0, 0);
            for (index, parts) in proposal {
                let n = 2500 * parts as u128;
                bought += routes[index].iter().fold(n, output);
                sold += routes[index].iter().rev().fold(n, input);
                cost += fee * routes[index].len() as u128;
            }
            best_out = best_out.max(bought - cost);
            if sold <= 11_000 {
                least_in = least_in.min(sold + cost);
            }
        }
        let buy = xone_optimizer::optimize_with_budgeted_candidate_checks(
            &pools,
            xone_optimizer::ExactInCandidates::from_search(&forward),
            &order,
            limits(4, 2, 64),
            refine(),
            CandidateChecks {
                priced_seed: None,
                max_plans: Some(64),
                evaluate: &mut |plan| {
                    let hops: usize = plan.routes.iter().map(|r| r.path.edges.len()).sum();
                    Ok(CandidateCost::Priced(amount(fee * hops as u128)))
                },
            },
        )
        .unwrap();
        let sell = xone_optimizer::exact_out::optimize_with_candidate_checks(
            &pools,
            &reverse.candidates,
            &order,
            &cap,
            limits(4, 2, 64),
            refine(),
            &mut |plan| {
                let hops: usize = plan.routes.iter().map(|r| r.edges.len()).sum();
                Ok(CandidateCost::Priced(amount(fee * hops as u128)))
            },
        )
        .unwrap();
        let receipt = &buy.optimization.allocation.routes;
        let payment = &sell.optimization.allocation.routes;
        assert_eq!((receipt.len(), payment.len()), (1, 1));
        let expected = &pools[routes[winner][0]].pool_id;
        assert_eq!(&receipt[0].path.edges[0].pool_id, expected);
        assert_eq!(&payment[0].edges[0].pool_id, expected);
        assert_eq!(
            buy.ranking.signed_objective_token_units,
            Some(best_out.to_string())
        );
        assert_eq!(
            sell.ranking.signed_objective_token_units,
            Some(least_in.to_string())
        );
    }
}

#[test]
fn exact_out_shared_orders_use_gross_input_only_to_schedule_pricing() {
    use xone_domain::v2_swap;
    use xone_optimizer::exact_out::{
        optimize_with_budgeted_candidate_checks, optimize_with_input_ordered_candidate_checks,
    };

    let block =
        serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap()
            .reference
            .block;
    for second_reserve in [1000, 1500] {
        let mut pools = [
            bound_pool(1, 1000, 2000),
            bound_pool(2, second_reserve, 2000),
            bound_pool(3, 1000, 2000),
            // An extra branch hop avoids duplicate factory pairs. For all q
            // here, floor(q * 10^9 / (10^9 + 1000 - q)) + 1 == q.
            bound_pool(4, 997_000_000, 1_000_001_000),
        ];
        let branch = "0x0000000000000000000000000000000000000012";
        let middle = "0x0000000000000000000000000000000000000013";
        pools[0].token1 = middle.into();
        pools[1].token0 = branch.into();
        pools[1].token1 = middle.into();
        pools[2].token0 = middle.into();
        pools[3].token1 = branch.into();
        for p in &mut pools {
            p.protocol = v2_swap::PROFILE.into();
            p.adapter_version = v2_swap::ADAPTER.into();
            let swap = v2_swap::V2SwapState {
                raw_balance0: p.reserve0.clone(),
                raw_balance1: p.reserve1.clone(),
                block_timestamp_last: 0,
                price0_cumulative_last: Amount::zero(),
                price1_cumulative_last: Amount::zero(),
                unlocked: true,
                factory_code_sha256: v2_swap::FACTORY_CODE_SHA256.into(),
                bank_block_number: block.number_or_slot,
                bank_block_hash: block.hash.clone(),
                bank_unix_timestamp: block.timestamp_ms / 1000,
            };
            let v2 = p.v2.as_mut().unwrap();
            v2.code_sha256 = v2_swap::PAIR_CODE_SHA256.into();
            v2.swap = Some(swap);
            p.validate().unwrap();
        }
        let output = amount(500);
        let mut paths = xone_routing::exact_out::search(
            &Graph::build(&pools).unwrap(),
            &pools,
            SELL,
            BUY,
            &output,
            Budget {
                split_parts: 2,
                max_hops: 3,
                max_candidates: 2,
                max_expansions: 32,
            },
            xone_routing::SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
        )
        .unwrap()
        .candidates;
        assert_eq!(paths.len(), 2);
        for _ in 0..2 {
            paths.reverse();
            let run = |prioritize: bool, slots: usize, stop: bool| {
                let optimize = if prioritize {
                    optimize_with_input_ordered_candidate_checks
                } else {
                    optimize_with_budgeted_candidate_checks
                };
                let mut seen = Vec::new();
                let result = optimize(
                    &pools,
                    &paths,
                    &output,
                    &amount(2000),
                    limits(2, 2, 4),
                    RefinementExecution {
                        execution: execution(),
                        refine_until: Instant::now() + Duration::from_secs(10),
                    },
                    CandidateChecks {
                        priced_seed: None,
                        max_plans: Some(slots),
                        evaluate: &mut |plan| {
                            if plan.routes.len() == 1 {
                                return Ok(CandidateCost::Priced(amount(1000)));
                            }
                            let first = &plan.routes[0].edges[0].pool_id;
                            seen.push((plan.required_input.clone(), first.clone()));
                            if stop && seen.len() == 2 {
                                return Ok(CandidateCost::BudgetExhausted);
                            }
                            // Putting the expensive prefix first saves gross input,
                            // but its fee more than cancels that saving.
                            let fee = if first == &pools[3].pool_id { 100 } else { 1 };
                            Ok(CandidateCost::Priced(amount(fee)))
                        },
                    },
                )
                .unwrap();
                (seen, result)
            };
            let (mut expected, baseline) = run(false, 4, false);
            assert_eq!(expected.len(), 2);
            assert_eq!(run(true, 3, false).0, expected);
            expected.sort_by(|x, y| x.0.cmp(&y.0));
            let (seen, priced) = run(true, 4, false);
            assert_eq!(seen, expected);
            if second_reserve != 1000 {
                assert!(seen[0].0 < seen[1].0);
                assert_eq!(seen[0].1, pools[3].pool_id);
            }
            let opt = priced.optimization;
            assert_eq!(opt.evaluations, 4);
            assert!(opt.grid_exhaustive);
            assert_eq!(opt.shared_split_candidates.len(), 2);
            assert_eq!(opt.allocation.routes[0].edges[0].pool_id, pools[0].pool_id);
            assert_eq!(
                opt.allocation.required_input,
                baseline.optimization.allocation.required_input
            );
            assert_eq!(priced.ranking.priced_candidates, 4);
            assert!(priced.ranking.best_single_route.is_some());
            let (_, stopped) = run(true, 4, true);
            assert!(!stopped.optimization.grid_exhaustive);
            assert_eq!(stopped.ranking.interrupted_candidates, 1);
            assert_eq!(stopped.ranking.priced_candidates, 3);
        }
    }
}

#[test]
fn two_fee_attempts_compare_a_single_route_and_a_split_in_both_directions() {
    let pools = [bound_pool(1, 1000, 2000), bound_pool(2, 1000, 2000)];
    let input = amount(400);
    let output = amount(500);
    let input_cap = amount(1000);
    let exact_in = paths_for_pair(&pools, SELL, BUY, 400, 2);
    let exact_out = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        SELL,
        BUY,
        &output,
        Budget {
            split_parts: 2,
            max_hops: 1,
            max_candidates: 2,
            max_expansions: 32,
        },
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap()
    .candidates;
    let refinement = || RefinementExecution {
        execution: execution(),
        refine_until: Instant::now() + Duration::from_secs(10),
    };
    let limits = limits(2, 2, 32);
    let assess = |seen: &mut Vec<usize>, routes| {
        if seen.len() == 2 {
            return Ok(CandidateCost::BudgetExhausted);
        }
        seen.push(routes);
        Ok(CandidateCost::Priced(amount(1)))
    };

    let mut exact_in_order = Vec::new();
    let priced_in = xone_optimizer::optimize_with_budgeted_candidate_checks(
        &pools,
        &exact_in,
        &input,
        limits,
        refinement(),
        CandidateChecks {
            priced_seed: None,
            max_plans: Some(2),
            evaluate: &mut |plan| assess(&mut exact_in_order, plan.routes.len()),
        },
    )
    .unwrap();
    let mut exact_out_order = Vec::new();
    let priced_out = xone_optimizer::exact_out::optimize_with_budgeted_candidate_checks(
        &pools,
        &exact_out,
        &output,
        &input_cap,
        limits,
        refinement(),
        CandidateChecks {
            priced_seed: None,
            max_plans: Some(2),
            evaluate: &mut |plan| assess(&mut exact_out_order, plan.routes.len()),
        },
    )
    .unwrap();

    assert_eq!(exact_in_order, [1, 2]);
    assert_eq!(exact_out_order, [1, 2]);
    assert!(priced_in.ranking.cost_adjustment_applied);
    assert!(priced_out.ranking.cost_adjustment_applied);
    assert_eq!(priced_in.optimization.allocation.routes.len(), 2);
    assert_eq!(priced_out.optimization.allocation.routes.len(), 2);
}

#[test]
fn limited_fee_search_compares_disjoint_split_topologies_before_refining_amounts() {
    check_disjoint_fee_search(6, false);
}

#[test]
fn shared_basis_filter_leaves_fee_attempts_for_disjoint_splits() {
    // Two singles compete first. One cannot bind to the ordered adapter,
    // so three of the four worker attempts remain. The second split probe
    // must reach the cheaper disjoint pair in both quote directions.
    check_disjoint_fee_search(4, true);
}

fn check_disjoint_fee_search(max_plans: usize, filter_single: bool) {
    let pools = [
        bound_pool(1, 1000, 2200),
        bound_pool(2, 1000, 2050),
        bound_pool(3, 1000, 2000),
        bound_pool(4, 1000, 1980),
    ];
    let input = amount(400);
    let output = amount(500);
    let input_cap = amount(1000);
    let exact_in = paths_for_pair(&pools, SELL, BUY, 400, 1);
    let exact_out = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        SELL,
        BUY,
        &output,
        Budget {
            split_parts: 1,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 32,
        },
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap()
    .candidates;
    let refinement = || RefinementExecution {
        execution: execution(),
        refine_until: Instant::now() + Duration::from_secs(10),
    };
    let limits = limits(4, 2, 128);
    let expensive = pools[..2]
        .iter()
        .map(|pool| pool.pool_id.as_str())
        .collect::<BTreeSet<_>>();
    let cheap = pools[2..]
        .iter()
        .map(|pool| pool.pool_id.clone())
        .collect::<BTreeSet<_>>();
    let assess = |seen: &mut Vec<BTreeSet<String>>, ids: BTreeSet<String>| {
        if filter_single && ids.len() == 1 && ids.contains(&pools[0].pool_id) {
            return Ok(CandidateCost::SharedBasisOnly);
        }
        if seen.len() == max_plans {
            return Ok(CandidateCost::BudgetExhausted);
        }
        let fee = if ids.iter().any(|id| expensive.contains(id.as_str())) {
            1000
        } else {
            1
        };
        seen.push(ids);
        Ok(CandidateCost::Priced(amount(fee)))
    };
    let mut in_order = Vec::new();
    let priced_in = xone_optimizer::optimize_with_budgeted_candidate_checks(
        &pools,
        &exact_in,
        &input,
        limits,
        refinement(),
        CandidateChecks {
            priced_seed: None,
            max_plans: Some(max_plans),
            evaluate: &mut |plan| {
                assess(
                    &mut in_order,
                    plan.routes
                        .iter()
                        .map(|r| r.path.edges[0].pool_id.clone())
                        .collect(),
                )
            },
        },
    )
    .unwrap();
    let mut out_order = Vec::new();
    let priced_out = xone_optimizer::exact_out::optimize_with_budgeted_candidate_checks(
        &pools,
        &exact_out,
        &output,
        &input_cap,
        limits,
        refinement(),
        CandidateChecks {
            priced_seed: None,
            max_plans: Some(max_plans),
            evaluate: &mut |plan| {
                assess(
                    &mut out_order,
                    plan.routes
                        .iter()
                        .map(|r| r.edges[0].pool_id.clone())
                        .collect(),
                )
            },
        },
    )
    .unwrap();
    for (order, ranking) in [
        (&in_order, &priced_in.ranking),
        (&out_order, &priced_out.ranking),
    ] {
        let singles = max_plans.div_ceil(2) - usize::from(filter_single);
        assert_eq!(order.len(), max_plans);
        assert!(order[..singles].iter().all(|ids| ids.len() == 1));
        assert_eq!(order[singles].len(), 2);
        assert_eq!(order[singles + 1], cheap);
        assert!(order[singles].is_disjoint(&order[singles + 1]));
        assert_eq!(
            ranking.execution_rejected_candidates,
            usize::from(filter_single)
        );
        assert_eq!(ranking.priced_candidates, max_plans);
        assert!(ranking.cost_adjustment_applied);
        assert_eq!(ranking.fee_topology_probes, 6);
        assert_eq!(ranking.fee_topology_candidates, 2);
    }
    assert_eq!(
        priced_in
            .optimization
            .allocation
            .routes
            .iter()
            .map(|r| r.path.edges[0].pool_id.clone())
            .collect::<BTreeSet<_>>(),
        cheap
    );
    assert_eq!(
        priced_out
            .optimization
            .allocation
            .routes
            .iter()
            .map(|r| r.edges[0].pool_id.clone())
            .collect::<BTreeSet<_>>(),
        cheap
    );
}

#[test]
fn exact_in_tries_other_route_orders_before_unbalanced_splits() {
    let pools = [
        bound_pool(1, 1_000, 3_000),
        bound_pool(2, 1_000, 2_000),
        bound_pool(3, 1_000, 1_000),
    ];
    let paths = paths_for_pair(&pools, SELL, BUY, 50, 4);
    let result = xone_optimizer::optimize_with_candidate_checks(
        &pools,
        &paths,
        &amount(100),
        limits(4, 2, 5),
        RefinementExecution {
            execution: execution(),
            refine_until: Instant::now() + Duration::from_secs(10),
        },
        &mut |allocation| {
            let accepted = matches!(allocation.routes.as_slice(), [first, second]
                if first.path.edges == paths[1].edges
                    && second.path.edges == paths[0].edges
                    && first.amount_in == amount(50));
            Ok(if accepted {
                CandidateCost::Priced(amount(0))
            } else {
                CandidateCost::ExecutionRejected
            })
        },
    )
    .unwrap();
    assert_eq!(result.optimization.evaluations, 5);
    assert_eq!(result.optimization.allocation.sell_amount, amount(100));
}

#[test]
fn over_subdivided_atomic_orders_score_every_distinct_allocation_once() {
    let pools = [
        bound_pool(1, 10_000, 45_000),
        bound_pool(2, 10_000, 40_000),
        bound_pool(3, 10_000, 35_000),
    ];
    let target = amount(3);
    let budget = limits(16, 3, 21);
    let exact_in = paths_for_pair(&pools, SELL, BUY, 3, 16);
    let exact_out = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        SELL,
        BUY,
        &target,
        Budget {
            split_parts: 16,
            max_hops: 1,
            max_candidates: 8,
            max_expansions: 100,
        },
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap()
    .candidates;
    let mut seen_in = BTreeSet::new();
    let selected_in = xone_optimizer::optimize_with_costs(
        &pools,
        &exact_in,
        &target,
        budget,
        execution(),
        &mut |allocation| {
            let ordered_atoms = allocation
                .routes
                .iter()
                .map(|route| {
                    (
                        route.path.edges[0].pool_id.clone(),
                        route.amount_in.to_string(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(seen_in.insert(ordered_atoms));
            Ok(Some(Amount::zero()))
        },
    )
    .unwrap();
    let mut seen_out = BTreeSet::new();
    let selected_out = xone_optimizer::exact_out::optimize_with_costs(
        &pools,
        &exact_out,
        &target,
        &amount(50),
        budget,
        execution(),
        &mut |allocation| {
            let ordered_atoms = allocation
                .routes
                .iter()
                .map(|route| {
                    (
                        route.edges[0].pool_id.clone(),
                        route.output_target().to_string(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(seen_out.insert(ordered_atoms));
            Ok(Some(Amount::zero()))
        },
    )
    .unwrap();
    // Three single routes, two cuts for each of six pairs, and six triples.
    assert_eq!(seen_in, seen_out);
    assert_eq!(seen_in.len(), 21);
    assert_eq!(selected_in.optimization.evaluations, 21);
    assert_eq!(selected_out.optimization.evaluations, 21);
    assert!(selected_in.optimization.grid_exhaustive);
    assert!(selected_out.optimization.grid_exhaustive);
}

#[test]
fn exact_in_seeded_splits_are_scored_only_once_within_the_bounded_search() {
    let pools = [
        pool("a", "A", "C", 1_000, 3_000),
        pool("b", "A", "C", 1_000, 2_900),
        pool("c", "A", "C", 1_000, 2_800),
    ];
    let mut seen = BTreeSet::new();
    let result = xone_optimizer::optimize_with_costs(
        &pools,
        &paths(&pools, 1_000, 10),
        &amount(1_000),
        limits(10, 3, 270),
        execution(),
        &mut |allocation| {
            let ordered_atoms = allocation
                .routes
                .iter()
                .map(|route| {
                    (
                        route.path.edges[0].pool_id.clone(),
                        route.amount_in.to_string(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(seen.insert(ordered_atoms));
            Ok(Some(Amount::zero()))
        },
    )
    .unwrap();
    assert!(result.optimization.budget_exhausted);
    assert!(seen.iter().any(|candidate| candidate.len() == 3));
    assert_eq!(result.ranking.evaluated_candidates, seen.len());
}

fn direct_exact_out_paths(
    pools: &[Pool],
    output: &Amount,
) -> Vec<xone_routing::exact_out::ExactOutPathQuote> {
    xone_routing::exact_out::search(
        &Graph::build(pools).unwrap(),
        pools,
        SELL,
        BUY,
        output,
        Budget {
            split_parts: 2,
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
    .unwrap()
    .candidates
    .into_iter().collect()
}

#[test]
fn interrupted_pricing_does_not_mask_or_imply_an_allocation_limit() {
    let pools = [
        bound_pool(1, 10_000, 15_000),
        bound_pool(2, 10_000, 12_000),
        bound_pool(3, 10_000, 11_000),
    ];
    let refinement = || RefinementExecution {
        execution: execution(),
        refine_until: Instant::now() + Duration::from_secs(10),
    };
    for count in [2, 3] {
        let pools = &pools[..count];
        let input = amount(101);
        let output = amount(100);
        let exact_in = paths_for_pair(pools, SELL, BUY, 101, 2);
        let exact_out = direct_exact_out_paths(pools, &output);
        assert_eq!((exact_in.len(), exact_out.len()), (count, count));
        let checks = || [CandidateCost::Priced(amount(3)), CandidateCost::Interrupted].into_iter();
        let mut assess_in = checks();
        let mut assess_out = checks();
        let result_in = xone_optimizer::optimize_with_candidate_checks(
            pools, &exact_in, &input, limits(2, 1, 2), refinement(),
            &mut |_| Ok(assess_in.next().unwrap()),
        ).unwrap();
        let result_out = xone_optimizer::exact_out::optimize_with_candidate_checks(
            pools, &exact_out, &output, &amount(300), limits(2, 1, 2), refinement(),
            &mut |_| Ok(assess_out.next().unwrap()),
        ).unwrap();
        assert_eq!(result_in.ranking.interrupted_candidates, 1);
        assert_eq!(result_out.ranking.interrupted_candidates, 1);
        let sell = result_in.optimization;
        let buy = result_out.optimization;
        assert_eq!((sell.evaluations, buy.evaluations), (2, 2));
        assert!(sell.budget_exhausted && buy.budget_exhausted);
        assert_eq!(sell.allocation_limit_hit, count > 2);
        assert_eq!(buy.allocation_limit_hit, count > 2);
    }
}

#[test]
fn rejected_or_unverified_routes_cannot_win_raw_or_priced_ranking() {
    let pools = [bound_pool(1, 10_000, 15_000), bound_pool(2, 10_000, 12_000)];
    let input = amount(101);
    let output = amount(100);
    let exact_in = paths_for_pair(&pools, SELL, BUY, 101, 2);
    let exact_out = direct_exact_out_paths(&pools, &output);
    let refinement = || RefinementExecution {
        execution: execution(),
        refine_until: Instant::now() + Duration::from_secs(10),
    };
    let limits = limits(2, 1, 16);
    for (priced, unverified) in [(false, false), (true, false), (false, true), (true, true)] {
        let assess = |pool_id: &str| {
            if pool_id == pools[0].pool_id {
                if unverified {
                    CandidateCost::ExecutionUnverified
                } else {
                    CandidateCost::ExecutionRejected
                }
            } else if priced {
                CandidateCost::Priced(amount(3))
            } else {
                CandidateCost::Unavailable
            }
        };
        let result_in = xone_optimizer::optimize_with_candidate_checks(
            &pools,
            &exact_in,
            &input,
            limits,
            refinement(),
            &mut |a| Ok(assess(&a.routes[0].path.edges[0].pool_id)),
        )
        .unwrap();
        let result_out = xone_optimizer::exact_out::optimize_with_candidate_checks(
            &pools,
            &exact_out,
            &output,
            &amount(300),
            limits,
            refinement(),
            &mut |a| Ok(assess(&a.routes[0].edges[0].pool_id)),
        )
        .unwrap();
        assert_eq!(
            result_in.optimization.allocation.routes[0].path.edges[0].pool_id,
            pools[1].pool_id
        );
        assert_eq!(
            result_out.optimization.allocation.routes[0].edges[0].pool_id,
            pools[1].pool_id
        );
        assert_eq!(
            result_in.optimization.single_route_baseline.unwrap().routes[0]
                .path
                .edges[0]
                .pool_id,
            pools[1].pool_id
        );
        assert_eq!(
            result_out
                .optimization
                .single_route_baseline
                .unwrap()
                .routes[0]
                .edges[0]
                .pool_id,
            pools[1].pool_id
        );
        for ranking in [&result_in.ranking, &result_out.ranking] {
            assert_eq!(ranking.evaluated_candidates, 2);
            assert_eq!(ranking.execution_rejected_candidates, usize::from(!unverified));
            assert_eq!(ranking.unverified_candidates, usize::from(unverified));
            assert_eq!(ranking.priced_candidates, usize::from(priced));
            assert_eq!(ranking.unavailable_candidates, usize::from(!priced));
            assert_eq!(ranking.cost_adjustment_applied, priced);
        }
    }
    for (assessment, expected) in [
        (CandidateCost::ExecutionRejected, "SIMULATION_FAILED"),
        (CandidateCost::ExecutionUnverified, "INDEPENDENT_SIMULATION_UNAVAILABLE"),
    ] {
        let rejected_in = xone_optimizer::optimize_with_candidate_checks(
            &pools, &exact_in, &input, limits, refinement(), &mut |_| Ok(assessment.clone()),
        );
        let rejected_out = xone_optimizer::exact_out::optimize_with_candidate_checks(
            &pools, &exact_out, &output, &amount(300), limits, refinement(),
            &mut |_| Ok(assessment.clone()),
        );
        assert_eq!(rejected_in.err().unwrap().0, expected);
        assert_eq!(rejected_out.err().unwrap().0, expected);
    }

    for assessments in [
        [CandidateCost::Priced(amount(3)), CandidateCost::BudgetExhausted],
        [CandidateCost::Interrupted, CandidateCost::Priced(amount(3))],
        [CandidateCost::PendingIndependentVerification, CandidateCost::Priced(amount(3))],
    ] {
        let mut assess_in = assessments.clone().into_iter();
        let mut assess_out = assessments.into_iter();
        let capped_in = xone_optimizer::optimize_with_candidate_checks(
            &pools,
            &exact_in,
            &input,
            limits,
            refinement(),
            &mut |_| Ok(assess_in.next().unwrap()),
        )
        .unwrap();
        let capped_out = xone_optimizer::exact_out::optimize_with_candidate_checks(
            &pools,
            &exact_out,
            &output,
            &amount(300),
            limits,
            refinement(),
            &mut |_| Ok(assess_out.next().unwrap()),
        )
        .unwrap();
        assert!(capped_in.optimization.budget_exhausted);
        assert!(capped_out.optimization.budget_exhausted);
        for ranking in [&capped_in.ranking, &capped_out.ranking] {
            assert!(ranking.cost_adjustment_applied);
            assert_eq!(ranking.evaluated_candidates, 1);
            assert_eq!(ranking.unavailable_candidates, 0);
            assert_eq!(ranking.interrupted_candidates, 1);
        }
    }
    let pending_in = xone_optimizer::optimize_with_candidate_checks(
        &pools, &exact_in, &input, limits, refinement(),
        &mut |_| Ok(CandidateCost::PendingIndependentVerification),
    ).unwrap();
    let pending_out = xone_optimizer::exact_out::optimize_with_candidate_checks(
        &pools, &exact_out, &output, &amount(300), limits, refinement(),
        &mut |_| Ok(CandidateCost::PendingIndependentVerification),
    ).unwrap();
    assert_eq!(pending_in.optimization.allocation.routes[0].path.edges[0].pool_id, pools[0].pool_id);
    assert_eq!(pending_out.optimization.allocation.routes[0].edges[0].pool_id, pools[0].pool_id);
    assert!(pending_in.optimization.budget_exhausted);
    assert!(pending_out.optimization.budget_exhausted);
    for ranking in [&pending_in.ranking, &pending_out.ranking] {
        assert!(!ranking.cost_adjustment_applied);
        assert_eq!(ranking.evaluated_candidates, 0);
        assert_eq!(ranking.interrupted_candidates, 2);
    }
}

#[test]
fn priced_refinement_cutoff_preserves_the_completed_candidate_and_cost_scope() {
    let pools = [
        pool("a", "A", "C", 1_000, 1_500),
        pool("b", "A", "C", 1_000, 1_200),
    ];
    let paths = paths(&pools, 101, 4);
    let cutoff = Instant::now();
    let cancelled = AtomicBool::new(false);
    for price in [Some(amount(3)), None] {
        let costed = xone_optimizer::optimize_with_costs_and_refinement(
            &pools,
            &paths,
            &amount(101),
            limits(4, 2, 32),
            RefinementExecution {
                execution: OptimizationExecution {
                    budget: Some((&cancelled, cutoff + Duration::from_secs(10))),
                    funds: None,
                },
                refine_until: cutoff,
            },
            &mut |_| Ok(price.clone()),
        )
        .unwrap();
        assert!(costed.optimization.refinement_deadline_hit);
        assert_eq!(costed.optimization.allocation.sell_amount, amount(101));
        assert_eq!(costed.ranking.evaluated_candidates, 1);
        assert_eq!(costed.ranking.cost_adjustment_applied, price.is_some());
        assert_eq!(costed.ranking.selected_cost_token_units, price);
    }
}
fn number(a: &Amount) -> u128 {
    a.to_string().parse().unwrap()
}
fn allocation_fee(a: &Allocation) -> u128 {
    a.routes
        .iter()
        .enumerate()
        .map(|(i, r)| {
            (i as u128 + 1) * (r.path.edges[0].pool_id.as_bytes()[0] as u128 % 7 + 1) * 19
                + number(&r.amount_in) % 11
        })
        .sum()
}

// Independent small-integer constant-product swaps. All physical reserves are
// replayed in proposal order, without routing/math/optimizer evaluation helpers.
fn original(
    pools: &[Pool],
    paths: &[PathQuote],
    input: u128,
    parts: usize,
    proposal: &[(usize, usize)],
) -> (i128, u128) {
    let mut state = pools
        .iter()
        .map(|p| {
            (
                p.pool_id.clone(),
                (number(&p.reserve0), number(&p.reserve1)),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let (mut used, mut total, mut fee) = (0, 0u128, 0u128);
    for (position, &(index, units)) in proposal.iter().enumerate() {
        let before = input * used as u128 / parts as u128;
        used += units;
        let mut n = input * used as u128 / parts as u128 - before;
        fee += (position as u128 + 1)
            * (paths[index].edges[0].pool_id.as_bytes()[0] as u128 % 7 + 1)
            * 19
            + n % 11;
        for edge in &paths[index].edges {
            let (a, b) = state.get_mut(&edge.pool_id).unwrap();
            let (rin, rout) = if edge.zero_for_one { (a, b) } else { (b, a) };
            let weighted = n * 997;
            let output = weighted * *rout / (*rin * 1000 + weighted);
            *rin += n;
            *rout -= output;
            n = output;
        }
        total += n;
    }
    (total as i128 - fee as i128, total)
}
fn grid(count: usize, parts: usize, splits: usize) -> Vec<Vec<(usize, usize)>> {
    fn visit(
        count: usize,
        parts: usize,
        splits: usize,
        used: usize,
        prefix: &mut Vec<(usize, usize)>,
        out: &mut Vec<Vec<(usize, usize)>>,
    ) {
        if used == parts {
            out.push(prefix.clone());
            return;
        }
        if prefix.len() == splits {
            return;
        }
        for next in 0..count {
            if prefix.iter().any(|(i, _)| *i == next) {
                continue;
            }
            for end in used + 1..=parts {
                prefix.push((next, end - used));
                visit(count, parts, splits, end, prefix, out);
                prefix.pop();
            }
        }
    }
    let mut out = vec![];
    visit(count, parts, splits, 0, &mut vec![], &mut out);
    out
}

#[test]
fn candidate_costs_match_independent_ordered_integer_grid_including_shared_state() {
    let scenarios = [
        vec![
            pool("a", "A", "C", 1000, 3000),
            pool("b", "A", "C", 1200, 2700),
            pool("c", "A", "C", 800, 1900),
        ],
        vec![
            pool("a", "A", "B", 3000, 6000),
            pool("b", "B", "C", 4000, 5000),
            pool("c", "A", "C", 1100, 2100),
            pool("d", "A", "B", 2800, 5700),
        ],
    ];
    for pools in scenarios {
        let candidates = paths(&pools, 103, 4);
        let proposals = grid(candidates.len(), 4, 3);
        let expected = proposals
            .iter()
            .map(|p| original(&pools, &candidates, 103, 4, p))
            .max()
            .unwrap();
        let mut calls = 0;
        let result = xone_optimizer::optimize_with_costs(
            &pools,
            &candidates,
            &amount(103),
            limits(4, 3, 100_000),
            execution(),
            &mut |a| {
                calls += 1;
                Ok(Some(amount(allocation_fee(a))))
            },
        )
        .unwrap();
        assert!(result.optimization.grid_exhaustive);
        assert!(!result.optimization.budget_exhausted);
        assert_eq!(calls, proposals.len());
        assert_eq!(result.ranking.evaluated_candidates, calls);
        assert_eq!(result.ranking.priced_candidates, calls);
        assert_eq!(result.ranking.unavailable_candidates, 0);
        assert!(result.ranking.cost_adjustment_applied);
        assert_eq!(
            result.ranking.signed_objective_token_units,
            Some(expected.0.to_string())
        );
        assert_eq!(
            number(&result.optimization.allocation.gross_buy_amount),
            expected.1
        );
        assert_eq!(number(&result.optimization.allocation.sell_amount), 103);
        assert_eq!(result.optimization.allocation.refund, Amount::zero());
    }
}

#[test]
fn negative_candidate_scores_are_not_clamped_or_ranked_by_gross_output() {
    let pools = vec![
        pool("a", "A", "C", 1000, 3000),
        pool("b", "A", "C", 1000, 2000),
    ];
    let candidates = paths(&pools, 100, 1);
    let result = xone_optimizer::optimize_with_costs(
        &pools,
        &candidates,
        &amount(100),
        limits(1, 1, 100),
        execution(),
        &mut |a| {
            let penalty = if a.routes[0].path.edges[0].pool_id == "b" {
                1
            } else {
                2
            };
            Ok(Some(amount(number(&a.gross_buy_amount) + penalty)))
        },
    )
    .unwrap();
    assert_eq!(
        result.optimization.allocation.routes[0].path.edges[0].pool_id,
        "b"
    );
    assert_eq!(
        result.ranking.signed_objective_token_units.as_deref(),
        Some("-1")
    );
    assert_eq!(
        result.ranking.objective,
        "MAXIMUM_OUTPUT_MINUS_CANDIDATE_COST"
    );
}

#[test]
fn one_missing_candidate_cost_restores_raw_best_for_the_same_evaluated_set() {
    let pools = vec![
        pool("a", "A", "C", 1000, 3000),
        pool("b", "A", "C", 1000, 2000),
    ];
    let mut candidates = paths(&pools, 100, 1);
    for unknown in ["a", "b"] {
        for _ in 0..2 {
            candidates.reverse();
            let result = xone_optimizer::optimize_with_costs(
                &pools,
                &candidates,
                &amount(100),
                limits(1, 1, 100),
                execution(),
                &mut |a| {
                    Ok(if a.routes[0].path.edges[0].pool_id == unknown {
                        None
                    } else {
                        Some(amount(1000))
                    })
                },
            )
            .unwrap();
            assert_eq!(
                result.optimization.allocation.routes[0].path.edges[0].pool_id,
                "a"
            );
            assert!(!result.ranking.cost_adjustment_applied);
            assert_eq!(result.ranking.unavailable_candidates, 1);
            assert_eq!(result.ranking.objective, "MAXIMUM_GROSS_BUY_AMOUNT");
            assert!(result.ranking.signed_objective_token_units.is_none());
            assert!(result.ranking.selected_cost_token_units.is_none());
        }
    }
}

#[test]
fn candidate_cost_errors_width_budget_and_cancellation_are_not_silenced() {
    let pools = vec![
        pool("a", "A", "C", 1000, 3000),
        pool("b", "A", "C", 1000, 2000),
    ];
    let candidates = paths(&pools, 100, 4);
    let error = xone_optimizer::optimize_with_costs(
        &pools,
        &candidates,
        &amount(100),
        limits(4, 2, 100),
        execution(),
        &mut |_| Err(err("COST_SOURCE_FAILED")),
    )
    .err()
    .unwrap();
    assert_eq!(error.0, "COST_SOURCE_FAILED");
    let error = xone_optimizer::optimize_with_costs(
        &pools,
        &candidates,
        &amount(100),
        limits(4, 2, 100),
        execution(),
        &mut |_| Ok(Some(Amount(BigUint::from(1u8) << 256usize))),
    )
    .err()
    .unwrap();
    assert_eq!(error.0, "AMOUNT_OVERFLOW");
    let result = xone_optimizer::optimize_with_costs(
        &pools,
        &candidates,
        &amount(100),
        limits(4, 2, 1),
        execution(),
        &mut |_| Ok(Some(amount(3))),
    )
    .unwrap();
    assert!(result.optimization.budget_exhausted);
    assert!(!result.optimization.grid_exhaustive);
    assert_eq!(result.ranking.evaluated_candidates, 1);
    let cancel = AtomicBool::new(false);
    let error = xone_optimizer::optimize_with_costs(
        &pools,
        &candidates,
        &amount(100),
        limits(4, 2, 100),
        OptimizationExecution {
            budget: Some((&cancel, Instant::now() + Duration::from_secs(3))),
            funds: None,
        },
        &mut |_| {
            cancel.store(true, Ordering::Relaxed);
            Ok(None)
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.0, "BUDGET_EXHAUSTED");
    let mut calls = 0;
    let error = xone_optimizer::optimize_with_costs(
        &pools,
        &candidates,
        &amount(100),
        limits(4, 2, 100),
        OptimizationExecution {
            budget: Some((
                &AtomicBool::new(false),
                Instant::now() - Duration::from_secs(1),
            )),
            funds: None,
        },
        &mut |_| {
            calls += 1;
            Ok(Some(amount(0)))
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.0, "BUDGET_EXHAUSTED");
    assert_eq!(calls, 0);
}

fn exact_data() -> Value {
    serde_json::from_str(include_str!("../../../test/contracts/v2-exact-out.json")).unwrap()
}

// Replay the extra capacity seed with the original V2 router's integer
// getAmountIn rule. The archived 39 proposals contain only ordered grid points.
fn check_capacity_seed(pools: &[Pool], a: &xone_optimizer::exact_out::ExactOutAllocation) {
    let mut state = pools.to_vec();
    let mut total = BigUint::default();
    for route in &a.routes {
        let mut output = route.amount_out.0.clone();
        for (i, edge) in route.edges.iter().enumerate().rev() {
            let pool = state
                .iter_mut()
                .find(|p| p.pool_id == edge.pool_id)
                .unwrap();
            let pool = &mut **pool;
            let (x, y) = if edge.zero_for_one {
                (&mut pool.reserve0.0, &mut pool.reserve1.0)
            } else {
                (&mut pool.reserve1.0, &mut pool.reserve0.0)
            };
            let input = &*x * &output * 1000u32 / ((&*y - &output) * 997u32) + 1u32;
            assert_eq!(route.amounts[i].0, input);
            assert_eq!(route.amounts[i + 1].0, output);
            *x += &input;
            *y -= output;
            output = input;
        }
        assert_eq!(route.amount_in.0, output);
        total += output;
    }
    assert_eq!(a.required_input.0, total);
}

fn exact_path_index(tokens: &[String], data: &Value) -> usize {
    let tokens = serde_json::json!(tokens);
    data["grid"]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .position(|p| *p == tokens)
        .unwrap()
}

fn exact_fee(a: &xone_optimizer::exact_out::ExactOutAllocation, data: &Value) -> u128 {
    a.routes
        .iter()
        .enumerate()
        .map(|(position, r)| {
            let index = exact_path_index(&r.tokens, data);
            (position as u128 + 1) * (index as u128 + 1) * 100_000_000_000_000_000_000_000
                + number(&r.amount_out) % 17
        })
        .sum()
}

#[test]
fn exact_out_costs_match_all_original_router_grid_results_without_inverting_exact_in() {
    let data = exact_data();
    let g = &data["grid"];
    let pools: Vec<Pool> = serde_json::from_value(g["pools"].clone()).unwrap();
    let target: Amount = g["target_output"].as_str().unwrap().parse().unwrap();
    let max: Amount = g["max_input"].as_str().unwrap().parse().unwrap();
    let funds = xone_routing::Funds {
        sender: g["context"]["sender"].as_str().unwrap(),
        recipient: g["context"]["recipient"].as_str().unwrap(),
    };
    let paths = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        data["identities"]["token0"]["address"].as_str().unwrap(),
        data["identities"]["token2"]["address"].as_str().unwrap(),
        &target,
        Budget {
            split_parts: 4,
            max_hops: 3,
            max_candidates: 32,
            max_expansions: 10_000,
        },
        xone_routing::SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(funds),
        },
    )
    .unwrap()
    .candidates;
    let originals = g["plans"].as_array().unwrap();
    assert_eq!(originals.len(), 39);
    let expected = originals
        .iter()
        .filter(|p| p["feasible"] == true)
        .map(|p| {
            let fee: u128 = p["proposal"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .map(|(position, r)| {
                    (position as u128 + 1)
                        * (r["path_index"].as_u64().unwrap() as u128 + 1)
                        * 100_000_000_000_000_000_000_000
                        + r["amount_out"].as_str().unwrap().parse::<u128>().unwrap() % 17
                })
                .sum();
            let input = p["required_input"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap();
            (input + fee, input)
        })
        .min()
        .unwrap();
    let mut matched = BTreeSet::new();
    let mut extra = Vec::new();
    let result = xone_optimizer::exact_out::optimize_with_costs(
        &pools,
        &paths,
        &target,
        &max,
        limits(4, 3, 100_000),
        OptimizationExecution {
            budget: None,
            funds: Some(funds),
        },
        &mut |a| {
            let fee = exact_fee(a, &data);
            let proposal = a
                .routes
                .iter()
                .map(|route| {
                    let path = exact_path_index(&route.tokens, &data);
                    serde_json::json!({"path_index": path, "amount_out": route.amount_out})
                })
                .collect::<Vec<_>>();
            if let Some(plan) = originals
                .iter()
                .find(|p| p["proposal"].as_array() == Some(&proposal))
            {
                assert_eq!(plan["feasible"], true);
                assert!(matched.insert(plan["id"].as_u64().unwrap()));
                assert_eq!(plan["required_input"], a.required_input.to_string());
            } else {
                check_capacity_seed(&pools, a);
                let input = number(&a.required_input);
                extra.push((input + fee, input));
            }
            Ok(Some(amount(fee)))
        },
    )
    .unwrap();
    assert!(result.optimization.grid_exhaustive);
    assert_eq!(matched.len(), 38);
    assert_eq!(extra.len(), 1);
    assert_eq!(result.optimization.off_grid_evaluations, extra.len());
    assert_eq!(
        result.optimization.evaluations,
        originals.len() + extra.len()
    );
    assert_eq!(
        result.ranking.evaluated_candidates,
        matched.len() + extra.len()
    );
    let expected = expected.min(extra[0]);
    assert!(result.ranking.cost_adjustment_applied);
    assert_eq!(
        result.ranking.signed_objective_token_units,
        Some(expected.0.to_string())
    );
    assert_eq!(
        number(&result.optimization.allocation.required_input),
        expected.1
    );
    assert_ne!(
        result.optimization.allocation.required_input.to_string(),
        g["best_required_input"].as_str().unwrap()
    );
    assert_eq!(result.optimization.allocation.target_output, target);
    assert_eq!(
        &result.optimization.allocation.required_input.0
            + &result.optimization.allocation.unused_input_budget.0,
        max.0
    );
    let mut calls = 0;
    let fallback = xone_optimizer::exact_out::optimize_with_costs(
        &pools,
        &paths,
        &target,
        &max,
        limits(4, 3, 100_000),
        OptimizationExecution {
            budget: None,
            funds: Some(funds),
        },
        &mut |a| {
            calls += 1;
            Ok(if calls == matched.len() + extra.len() {
                None
            } else {
                Some(amount(exact_fee(a, &data)))
            })
        },
    )
    .unwrap();
    assert_eq!(calls, matched.len() + extra.len());
    assert_eq!(
        fallback.optimization.allocation.required_input.to_string(),
        g["best_required_input"].as_str().unwrap()
    );
    assert!(!fallback.ranking.cost_adjustment_applied);
    assert_eq!(fallback.ranking.objective, "MINIMUM_REQUIRED_SELL_AMOUNT");
    let maximum = Amount((BigUint::from(1u8) << 256usize) - BigUint::from(1u8));
    let wide = xone_optimizer::exact_out::optimize_with_costs(
        &pools,
        &paths,
        &target,
        &max,
        limits(4, 3, 100_000),
        OptimizationExecution {
            budget: None,
            funds: Some(funds),
        },
        &mut |_| Ok(Some(maximum.clone())),
    )
    .unwrap();
    assert_eq!(
        wide.ranking.signed_objective_token_units,
        Some((&maximum.0 + &wide.optimization.allocation.required_input.0).to_string())
    );
    let failure = xone_optimizer::exact_out::optimize_with_costs(
        &pools,
        &paths,
        &target,
        &max,
        limits(4, 3, 100_000),
        OptimizationExecution {
            budget: None,
            funds: Some(funds),
        },
        &mut |_| Err(err("COST_SOURCE_FAILED")),
    )
    .err()
    .unwrap();
    assert_eq!(failure.0, "COST_SOURCE_FAILED");
    let cancel = AtomicBool::new(false);
    let cancelled = xone_optimizer::exact_out::optimize_with_costs(
        &pools,
        &paths,
        &target,
        &max,
        limits(4, 3, 100_000),
        OptimizationExecution {
            budget: Some((&cancel, Instant::now() + Duration::from_secs(3))),
            funds: Some(funds),
        },
        &mut |_| {
            cancel.store(true, Ordering::Relaxed);
            Ok(Some(amount(0)))
        },
    )
    .err()
    .unwrap();
    assert_eq!(cancelled.0, "BUDGET_EXHAUSTED");
}
