//! Exhaust every atomic split and both execution orders, independently of the
//! optimizer grid and protocol math. The two tails share the same first pair.
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{protocols::V2State, Amount, Pool, Snapshot};
use xone_optimizer::{exact_out, optimize_with_costs, OptimizationExecution, OptimizationLimits};
use xone_routing::{Budget, Graph, SearchExecution};

const TOTAL: u64 = 17;
const RESERVES: [(u64, u64); 4] = [(40, 100), (30, 42), (28, 45), (100, 122)];
const PATHS: [&[usize]; 2] = [&[0, 1], &[0, 2, 3]];
type Plan = Vec<(usize, u64)>; // branch, specified amount

fn amount(n: u64) -> Amount {
    Amount(n.into())
}

fn pools() -> Vec<Pool> {
    let base: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    [(1, 2), (2, 4), (2, 3), (3, 4)]
        .into_iter()
        .enumerate()
        .map(|(i, (a, b))| {
            let mut pool = base.pools[0].clone();
            pool.pool_id = format!("0x{:040x}", i + 10);
            pool.token0 = format!("0x{a:040x}");
            pool.token1 = format!("0x{b:040x}");
            pool.reserve0 = amount(RESERVES[i].0);
            pool.reserve1 = amount(RESERVES[i].1);
            pool.v2 = Some(V2State {
                swap: None,
                factory: format!("0x{}", "44".repeat(20)),
                code_sha256: "aa".repeat(32),
            });
            pool
        })
        .collect()
}

fn replay(plan: &Plan, exact_out: bool) -> u64 {
    let mut state = RESERVES;
    let mut total = 0;
    for &(branch, mut q) in plan {
        let path = PATHS[branch];
        for i in 0..path.len() {
            let index = if exact_out { path.len() - 1 - i } else { i };
            let (x, y) = &mut state[path[index]];
            let (sold, bought) = if exact_out {
                ((*x * q * 1000).div_ceil((*y - q) * 997), q)
            } else {
                (q, *y * q * 997 / (*x * 1000 + q * 997))
            };
            assert!(sold > 0 && bought > 0);
            *x += sold;
            *y -= bought;
            q = if exact_out { sold } else { bought };
        }
        total += q;
    }
    total
}

fn oracle(exact_out: bool) -> BTreeMap<Plan, u64> {
    let mut table = BTreeMap::new();
    for first in 0..2 {
        for n in 1..=TOTAL {
            let mut plan = vec![(first, n)];
            if n < TOTAL {
                plan.push((1 - first, TOTAL - n));
            }
            let value = replay(&plan, exact_out);
            table.insert(plan, value);
        }
    }
    assert!((1..TOTAL)
        .any(|n| { table[&vec![(0, n), (1, TOTAL - n)]] != table[&vec![(1, TOTAL - n), (0, n)]] }));
    table
}

fn fee(plan: &Plan, per_hop: u64) -> u64 {
    plan.iter()
        .map(|&(b, _)| PATHS[b].len() as u64 * per_hop)
        .sum()
}

#[test]
fn shared_prefix_prices_every_order_and_returns_best_seen_when_truncated() {
    let pools = pools();
    let graph = Graph::build(&pools).unwrap();
    let (sell, buy) = (&pools[0].token0, &pools[1].token1);
    let total = amount(TOTAL);
    let budget = Budget {
        split_parts: TOTAL as usize,
        max_hops: 3,
        max_candidates: 8,
        max_expansions: 256,
    };
    let inputs = xone_routing::search(&graph, &pools, sell, buy, &total, budget).unwrap();
    let outputs = xone_routing::exact_out::search(
        &graph,
        &pools,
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
    for exact_out in [false, true] {
        let table = oracle(exact_out);
        for (per_hop, cap) in [(0, 128), (3, 128), (3, 6)] {
            let limits = OptimizationLimits {
                parts: TOTAL as usize,
                max_splits: 2,
                max_evaluations: cap,
            };
            let execution = OptimizationExecution {
                budget: None,
                funds: None,
            };
            let mut seen = BTreeSet::new();
            let mut price = |plan: Plan, actual: &Amount| {
                assert_eq!(*actual, amount(table[&plan]));
                let cost = fee(&plan, per_hop);
                seen.insert(plan);
                Ok(Some(amount(cost)))
            };
            let key = |hops: usize, specified: &Amount| {
                (hops - 2, specified.to_string().parse::<u64>().unwrap())
            };
            let (rank, value, routes, exhaustive, exhausted, evaluations) = if exact_out {
                let result = exact_out::optimize_with_costs(
                    &pools,
                    &outputs.candidates,
                    &total,
                    &amount(100),
                    limits,
                    execution,
                    &mut |a| {
                        price(
                            a.routes
                                .iter()
                                .map(|r| key(r.edges.len(), &r.amount_out))
                                .collect(),
                            &a.required_input,
                        )
                    },
                )
                .unwrap();
                let o = result.optimization;
                assert_eq!(o.allocation.target_output, total);
                (
                    result.ranking,
                    o.allocation.required_input,
                    o.allocation.routes.len(),
                    o.grid_exhaustive,
                    o.budget_exhausted,
                    o.evaluations,
                )
            } else {
                let result = optimize_with_costs(
                    &pools,
                    &inputs.candidates,
                    &total,
                    limits,
                    execution,
                    &mut |a| {
                        price(
                            a.routes
                                .iter()
                                .map(|r| key(r.path.edges.len(), &r.amount_in))
                                .collect(),
                            &a.gross_buy_amount,
                        )
                    },
                )
                .unwrap();
                let o = result.optimization;
                assert_eq!(o.allocation.sell_amount, total);
                (
                    result.ranking,
                    o.allocation.gross_buy_amount,
                    o.allocation.routes.len(),
                    o.grid_exhaustive,
                    o.budget_exhausted,
                    o.evaluations,
                )
            };
            assert!(evaluations <= cap);
            assert_eq!(exhaustive, cap >= table.len());
            assert_eq!(exhausted, !exhaustive);
            if exhaustive {
                assert_eq!(seen.len(), table.len());
                assert_eq!(routes, if per_hop == 0 { 2 } else { 1 });
            }
            let objective = |p: &Plan| {
                let gross = table[p] as i64;
                let cost = fee(p, per_hop) as i64;
                if exact_out {
                    gross + cost
                } else {
                    gross - cost
                }
            };
            let best = seen
                .iter()
                .min_by_key(|p| {
                    if exact_out {
                        objective(p)
                    } else {
                        -objective(p)
                    }
                })
                .unwrap();
            assert_eq!(
                rank.signed_objective_token_units,
                Some(objective(best).to_string())
            );
            assert_eq!(
                rank.selected_cost_token_units,
                Some(amount(fee(best, per_hop)))
            );
            assert_eq!(value, amount(table[best]));
        }
    }
}
