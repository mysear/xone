use serde_json::Value;
use std::{collections::BTreeMap, sync::OnceLock};
use xone_domain::{Amount, Pool};
use xone_optimizer::{evaluate_allocation, AllocatedRoute};
use xone_routing::{evaluate_path, Graph, PathQuote};
fn native() -> &'static Value {
    static NATIVE: OnceLock<Value> = OnceLock::new();
    NATIVE.get_or_init(|| {
        serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/v2-complete.json"
            ))
            .unwrap(),
        )
        .unwrap()
    })
}

#[test]
fn both_amount_directions_retain_a_shared_basis_when_ordered_execution_is_unavailable_or_capped() {
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    use xone_optimizer::{
        cost_scoring::{CandidateChecks, CandidateCost},
        OptimizationExecution, OptimizationLimits, RefinementExecution,
    };
    use xone_routing::{Budget, Funds, SearchExecution};

    let template: Pool = serde_json::from_value(native()["sequences"][0]["steps"][0]["pool"].clone()).unwrap();
    let address = |number: u8| format!("0x{number:040x}");
    let pools: Vec<_> = [(10, 1, 2), (11, 2, 4), (12, 2, 3), (13, 3, 4)]
        .into_iter().map(|(id, first, second)| {
            let mut pool = template.clone();
            pool.pool_id = address(id);
            pool.token0 = address(first);
            pool.token1 = address(second);
            pool.reserve0 = Amount(3_000_000u32.into());
            pool.reserve1 = pool.reserve0.clone();
            let data = &mut *pool;
            let swap = data.v2.as_mut().unwrap().swap.as_mut().unwrap();
            swap.raw_balance0 = data.reserve0.clone();
            swap.raw_balance1 = data.reserve1.clone();
            pool
        }).collect();
    let graph = Graph::build(&pools).unwrap();
    let sell = address(1);
    let buy = address(4);
    let caller = address(8);
    let recipient = address(9);
    let funds = Funds { sender: &caller, recipient: &recipient };
    let input = Amount(100_000u32.into());
    let output = Amount(50_000u32.into());
    let budget = Budget { max_hops: 3, max_candidates: 8, max_expansions: 256, split_parts: 2 };
    let limits = OptimizationLimits { max_splits: 2, parts: 2, max_evaluations: 64 };
    let refine = || RefinementExecution {
        execution: OptimizationExecution { funds: Some(funds), budget: None },
        refine_until: Instant::now() + Duration::from_secs(10),
    };
    let in_paths = xone_routing::search(&graph, &pools, &sell, &buy, &input, budget).unwrap();
    let out_paths = xone_routing::exact_out::search(
        &graph, &pools, &sell, &buy, &output, budget,
        SearchExecution { max_pools_per_hop: None, control: None, funds: Some(funds) },
    ).unwrap();
    for (price_first, unpriced) in [
        (false, CandidateCost::SharedBasisOnly),
        (false, CandidateCost::SharedBasisAfterFeeBudget),
        (true, CandidateCost::SharedBasisAfterFeeBudget),
    ] {
        let assess = |checked: &mut usize, routes| {
            let first = *checked == 0;
            *checked += 1;
            if price_first && first {
                assert_eq!(routes, 1);
                Ok(CandidateCost::Priced(Amount(1u8.into())))
            } else {
                Ok(unpriced.clone())
            }
        };
        let (mut checked_in, mut checked_out) = (0, 0);
        let exact_in = xone_optimizer::optimize_with_budgeted_candidate_checks(
            &pools, &in_paths.candidates, &input, limits, refine(),
            CandidateChecks {
                priced_seed: None,
                max_plans: price_first.then_some(1),
                evaluate: &mut |plan| assess(&mut checked_in, plan.routes.len()),
            },
        ).unwrap();
        let exact_out = xone_optimizer::exact_out::optimize_with_budgeted_candidate_checks(
            &pools, &out_paths.candidates, &output, &input, limits, refine(),
            CandidateChecks {
                priced_seed: None,
                max_plans: price_first.then_some(1),
                evaluate: &mut |plan| assess(&mut checked_out, plan.routes.len()),
            },
        ).unwrap();
        assert_eq!(exact_in.optimization.ordered_execution_available, price_first);
        assert_eq!(exact_out.optimization.ordered_execution_available, price_first);
        assert_eq!(exact_in.ranking.cost_adjustment_applied, price_first);
        assert_eq!(exact_out.ranking.cost_adjustment_applied, price_first);
        if matches!(unpriced, CandidateCost::SharedBasisAfterFeeBudget) {
            assert!(exact_in.optimization.budget_exhausted && exact_out.optimization.budget_exhausted);
            assert!(!exact_in.optimization.grid_exhaustive && !exact_out.optimization.grid_exhaustive);
            assert_eq!(exact_in.ranking.priced_candidates, usize::from(price_first));
            assert_eq!(exact_out.ranking.priced_candidates, usize::from(price_first));
        }
        let shared_in = exact_in.optimization.shared_split_candidates.iter()
            .find_map(|basis| xone_optimizer::shared_v2::quote_prefix(&pools, basis)).unwrap();
        let (basis, shared_out) = exact_out.optimization.shared_split_candidates.iter()
            .find_map(|basis| {
                let checks = Cell::new(0);
                let candidate = xone_optimizer::shared_v2::quote_prefix_exact_out_with_budget(
                    &pools, basis, funds, &|| {
                        checks.set(checks.get() + 1);
                        checks.get() <= 2
                    },
                )?;
                Some((basis, candidate))
            }).unwrap();
        assert_eq!(shared_in.sell_amount, input);
        assert_eq!(shared_out.buy_amount, output);
        assert_eq!(
            xone_optimizer::shared_v2::replay_prefix_exact_out(&pools, basis, funds, &shared_out),
            Some(shared_out.clone()),
        );
        let mut changed = shared_out;
        changed.steps[1].amount_in.0 += 1u8;
        assert!(xone_optimizer::shared_v2::replay_prefix_exact_out(&pools, basis, funds, &changed).is_none());
    }
}
#[test]
fn disjoint_triples_replay_integer_winners_on_both_sides_of_the_common_pool() {
    use xone_optimizer::{exact_out, shared_v2};
    use xone_routing::Funds;

    let template: Pool = serde_json::from_value(native()["sequences"][0]["steps"][0]["pool"].clone()).unwrap();
    let addr = |n: u8| format!("0x{n:040x}");
    let atoms = |n: u32| Amount(n.into());
    let pools: Vec<_> = [
        (1, 31, 32, 450), (2, 32, 33, 300), (3, 33, 35, 300),
        (4, 32, 34, 250), (5, 34, 35, 250), (6, 32, 36, 275), (7, 35, 36, 275),
    ].into_iter().map(|(id, first, second, reserve)| {
        let mut pool = template.clone();
        pool.pool_id = addr(id);
        pool.token0 = addr(first);
        pool.token1 = addr(second);
        pool.reserve0 = atoms(reserve);
        pool.reserve1 = atoms(reserve);
        let swap = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
        swap.raw_balance0 = atoms(reserve);
        swap.raw_balance1 = atoms(reserve);
        pool
    }).collect();
    let graph = Graph::build(&pools).unwrap();
    let path = |via, reverse, units| {
        let mut tokens = vec![addr(31), addr(32), addr(via), addr(35)];
        if reverse {
            tokens.reverse();
        }
        let edges = tokens.windows(2).map(|pair| {
            graph.adjacency[&pair[0]].iter().find(|e| e.to == pair[1]).unwrap().clone()
        }).collect();
        PathQuote { edges, tokens, amount_in: atoms(units), amount_out: Amount::zero() }
    };
    // Fixed-branch optima from independent exhaustive replay on the seven-pool graph.
    for (reverse, shares, expected) in [(false, [39, 35, 36], 71), (true, [28, 27, 27], 58)] {
        let routes = [33, 34, 36].into_iter().zip(shares).map(|(via, units)| AllocatedRoute {
            path: path(via, reverse, units),
            amount_in: atoms(units),
            amount_out: Amount::zero(),
        }).collect::<Vec<_>>();
        let basis = evaluate_allocation(&pools, &routes, &Amount::zero()).unwrap();
        let checks = std::cell::Cell::new(0usize);
        let count = || {
            checks.set(checks.get() + 1);
            true
        };
        let (quote, stats) = if reverse {
            shared_v2::quote_suffix_with_stats(&pools, &basis, &|| true)
        } else {
            shared_v2::quote_prefix_with_stats(&pools, &basis, &count)
        };
        let quote = quote.unwrap();
        assert_eq!(quote.buy_amount, atoms(expected));
        assert!(stats.branch_evaluations <= shared_v2::BRANCH_EVALUATIONS);
        let replay = if reverse { shared_v2::replay_suffix } else { shared_v2::replay_prefix };
        assert_eq!(replay(&pools, &basis, &quote), Some(quote));
        if !reverse {
            // Cancel during the reserve scan. Keep the completed previous
            // winner without charging the three extra branch evaluations.
            let remaining = std::cell::Cell::new(checks.get() - 3);
            let (prior, prior_stats) = shared_v2::quote_prefix_with_stats(&pools, &basis, &|| {
                remaining.set(remaining.get().saturating_sub(1));
                remaining.get() > 0
            });
            assert_eq!(prior.unwrap().buy_amount, atoms(70));
            assert_eq!(prior_stats.branch_evaluations + 3, stats.branch_evaluations);
        }
    }
    let caller = addr(51);
    let recipient = addr(52);
    let funds = Funds { sender: &caller, recipient: &recipient };
    // Buying 100 or 126 requires the branches to produce 129 or 176 units.
    // The previous 128-unit cutoff left their best inputs at 192 and 312.
    for (target, shares, expected) in [
        (58, [(36, 19), (33, 21), (34, 18)], 82),
        (100, [(33, 44), (34, 30), (36, 26)], 191),
        (126, [(33, 55), (36, 40), (34, 31)], 311),
    ] {
        let proposals = shares.map(|(via, units)| exact_out::ExactOutProposal {
            edges: path(via, true, units).edges,
            amount_out: atoms(units),
        });
        let basis = exact_out::evaluate_allocation(
            &pools, &proposals, &atoms(target), &atoms(1000), funds,
        ).unwrap();
        let (quote, stats) =
            shared_v2::quote_suffix_exact_out_with_stats(&pools, &basis, funds, &|| true);
        let quote = quote.unwrap();
        assert_eq!(quote.sell_amount, atoms(expected));
        assert!(stats.branch_evaluations <= shared_v2::BRANCH_EVALUATIONS);
        assert_eq!(shared_v2::replay_suffix_exact_out(&pools, &basis, funds, &quote), Some(quote));
    }
}

#[test]
fn original_same_order_chunks_reuse_complete_donation_state_in_shared_allocation() {
    let sequence = &native()["sequences"][0];
    let steps = sequence["steps"].as_array().unwrap();
    assert_eq!(sequence["name"], "donation-forward-reverse");
    for start in [0, 2] {
        let original: Pool = serde_json::from_value(steps[start]["pool"].clone()).unwrap();
        let sell = steps[start]["token_in"].as_str().unwrap();
        let buy = steps[start]["token_out"].as_str().unwrap();
        let graph = Graph::build(std::slice::from_ref(&original)).unwrap();
        let edge = graph.adjacency[sell]
            .iter()
            .find(|e| e.to == buy)
            .unwrap()
            .clone();
        let mut state = BTreeMap::from([(original.pool_id.clone(), original.clone())]);
        let mut routes = Vec::new();
        let mut total = Amount::zero();
        for step in &steps[start..start + 2] {
            assert_eq!(
                step["execution_timestamp"].as_u64().unwrap(),
                original
                    .v2
                    .as_ref()
                    .unwrap()
                    .swap
                    .as_ref()
                    .unwrap()
                    .bank_unix_timestamp
            );
            assert_eq!(
                serde_json::to_value(&state[&original.pool_id]).unwrap(),
                step["pool"]
            );
            let input: Amount = step["amount_in"].as_str().unwrap().parse().unwrap();
            let out = evaluate_path(&mut state, std::slice::from_ref(&edge), &input).unwrap();
            assert_eq!(
                out.to_string(),
                step["expected"]["amount_out"].as_str().unwrap()
            );
            let expected: Pool =
                serde_json::from_value(step["expected"]["pool_after"].clone()).unwrap();
            assert_eq!(state[&original.pool_id], expected);
            total.0 += &input.0;
            routes.push(AllocatedRoute {
                path: PathQuote {
                    amount_in: Amount::zero(),
                    amount_out: Amount::zero(),
                    edges: vec![edge.clone()],
                    tokens: vec![sell.into(), buy.into()],
                },
                amount_in: input,
                amount_out: out,
            });
        }
        let allocation =
            evaluate_allocation(std::slice::from_ref(&original), &routes, &Amount::zero()).unwrap();
        assert_eq!(allocation.sell_amount, total);
        assert_eq!(allocation.refund, Amount::zero());
        assert_eq!(
            allocation.gross_buy_amount.0,
            &routes[0].amount_out.0 + &routes[1].amount_out.0
        );
        assert_eq!(allocation.routes[1].amount_out, routes[1].amount_out);
        assert_eq!(
            original,
            serde_json::from_value::<Pool>(steps[start]["pool"].clone()).unwrap()
        );
    }
}
#[test]
fn original_eight_fixed_clock_path_steps_preserve_all_pool_writes() {
    let mut count = 0;
    for sequence in native()["sequences"].as_array().unwrap().iter().take(3) {
        let original: Pool = serde_json::from_value(sequence["pool"].clone()).unwrap();
        let graph = Graph::build(std::slice::from_ref(&original)).unwrap();
        let mut state = BTreeMap::from([(original.pool_id.clone(), original.clone())]);
        for step in sequence["steps"].as_array().unwrap() {
            let sell = step["token_in"].as_str().unwrap();
            let buy = step["token_out"].as_str().unwrap();
            let edge = graph.adjacency[sell].iter().find(|e| e.to == buy).unwrap();
            let input: Amount = step["amount_in"].as_str().unwrap().parse().unwrap();
            let output = evaluate_path(&mut state, std::slice::from_ref(edge), &input).unwrap();
            assert_eq!(
                output.to_string(),
                step["expected"]["amount_out"].as_str().unwrap()
            );
            assert_eq!(
                state[&original.pool_id],
                serde_json::from_value::<Pool>(step["expected"]["pool_after"].clone()).unwrap()
            );
            count += 1;
        }
    }
    assert_eq!(count, 8);
}
