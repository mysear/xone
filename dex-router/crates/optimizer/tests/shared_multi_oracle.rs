//! Compare every ordered integer allocation against a separate V2 ledger.
//! Pools 0..3 are alternatives; pool 3 is the common first or last hop.
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};
use xone_domain::{protocols::V2State, Amount, Pool, Snapshot};
use xone_optimizer::{
    exact_out, optimize_with_costs_and_refinement, OptimizationExecution, OptimizationLimits,
    RefinementExecution,
};
use xone_routing::{Budget, Edge, Graph, SearchExecution};

const TOTAL: u64 = 17;
type Reserves = [(u64, u64); 4];
type Plan = Vec<(usize, u64)>;

fn amount(n: u64) -> Amount {
    Amount(n.into())
}

fn pools(reserves: Reserves, prefix: bool) -> Vec<Pool> {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    reserves
        .into_iter()
        .enumerate()
        .map(|(i, (x, y))| {
            let mut pool = snapshot.pools[0].clone();
            let from = if (i == 3) == prefix { 1 } else { 2 };
            pool.pool_id = format!("0x{:040x}", i + 10);
            pool.token0 = format!("0x{from:040x}");
            pool.token1 = format!("0x{:040x}", from + 1);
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

struct Fill {
    gross: u64,
    traces: Vec<[Amount; 3]>,
}

fn replay(mut state: Reserves, plan: &Plan, prefix: bool, out: bool) -> Fill {
    let mut gross = 0;
    let mut traces = vec![];
    for &(branch, n) in plan {
        let mut q = n;
        let mut trace = [n; 3];
        for (i, p) in (if prefix != out {
            [3, branch]
        } else {
            [branch, 3]
        })
        .into_iter()
        .enumerate()
        {
            let (x, y) = state[p];
            let (sold, bought) = if out {
                ((1000 * x * q).div_ceil(997 * (y - q)), q)
            } else {
                (q, 997 * q * y / (1000 * x + 997 * q))
            };
            assert!(sold > 0 && bought > 0);
            state[p] = (x + sold, y - bought);
            q = if out { sold } else { bought };
            trace[if out { 1 - i } else { i + 1 }] = q;
        }
        gross += q;
        traces.push(trace.map(amount));
    }
    Fill { gross, traces }
}

fn enumerate(plan: &mut Plan, remaining: u64, splits: usize, visit: &mut impl FnMut(&Plan)) {
    if remaining == 0 {
        visit(plan);
    } else if plan.len() < splits {
        for branch in 0..3 {
            if plan.iter().any(|&(b, _)| b == branch) {
                continue;
            }
            for n in 1..=remaining {
                plan.push((branch, n));
                enumerate(plan, remaining - n, splits, visit);
                plan.pop();
            }
        }
    }
}

fn check(
    reserves: Reserves,
    prefix: bool,
    out: bool,
    splits: usize,
    fee: u64,
    expected: (u64, u64),
) {
    let mut table = BTreeMap::new();
    enumerate(&mut vec![], TOTAL, splits, &mut |plan| {
        table.insert(plan.clone(), replay(reserves, plan, prefix, out));
    });
    // 3 singles, 6 * 16 ordered pairs and optionally 6 * C(16,2) triples.
    assert_eq!(table.len(), if splits == 3 { 819 } else { 99 });
    let pools = pools(reserves, prefix);
    let graph = Graph::build(&pools).unwrap();
    let (sell, buy) = (format!("0x{:040x}", 1), format!("0x{:040x}", 3));
    let total = amount(TOTAL);
    let budget = Budget {
        split_parts: 4,
        max_hops: 2,
        max_candidates: 8,
        max_expansions: 256,
    };
    let key = |edges: &[Edge], q: &Amount| {
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[usize::from(!prefix)].pool_id, pools[3].pool_id);
        let branch = pools
            .iter()
            .position(|p| p.pool_id == edges[usize::from(prefix)].pool_id)
            .unwrap();
        (branch, q.to_string().parse::<u64>().unwrap())
    };
    for (per_route, cap) in [(0, 4096), (fee, 4096), (fee, 40)] {
        let limits = OptimizationLimits {
            parts: 4,
            max_splits: splits,
            max_evaluations: cap,
        };
        let refinement = RefinementExecution {
            execution: OptimizationExecution {
                budget: None,
                funds: None,
            },
            refine_until: Instant::now() + Duration::from_secs(30),
        };
        let cost = |plan: &Plan| per_route * plan.len() as u64;
        let mut seen = BTreeSet::new();
        let mut price = |plan: Plan, actual: &Amount, traces: Vec<&[Amount]>| {
            let fill = &table[&plan];
            assert_eq!(actual, &amount(fill.gross));
            assert_eq!(
                traces,
                fill.traces.iter().map(|a| a.as_slice()).collect::<Vec<_>>()
            );
            let charge = amount(cost(&plan));
            seen.insert(plan);
            Ok(Some(charge))
        };
        let (rank, selected, exhausted, evaluations) = if out {
            let paths = xone_routing::exact_out::search(
                &graph,
                &pools,
                &sell,
                &buy,
                &total,
                budget,
                SearchExecution {
                    max_pools_per_hop: None,
                    control: None,
                    funds: None,
                },
            )
            .unwrap();
            assert_eq!(paths.candidates.len(), 3);
            let extract = |a: &exact_out::ExactOutAllocation| {
                a.routes
                    .iter()
                    .map(|r| key(&r.edges, &r.amount_out))
                    .collect::<Plan>()
            };
            let r = exact_out::optimize_with_costs_and_refinement(
                &pools,
                &paths.candidates,
                &total,
                &amount(1000),
                limits,
                refinement,
                &mut |a| {
                    price(
                        extract(a),
                        &a.required_input,
                        a.routes.iter().map(|r| r.amounts.as_slice()).collect(),
                    )
                },
            )
            .unwrap();
            let o = r.optimization;
            let plan = extract(&o.allocation);
            assert_eq!(o.allocation.required_input, amount(table[&plan].gross));
            (r.ranking, plan, o.budget_exhausted, o.evaluations)
        } else {
            let paths = xone_routing::search(&graph, &pools, &sell, &buy, &total, budget).unwrap();
            assert_eq!(paths.candidates.len(), 3);
            let extract = |a: &xone_optimizer::Allocation| {
                a.routes
                    .iter()
                    .map(|r| key(&r.path.edges, &r.amount_in))
                    .collect::<Plan>()
            };
            let r = optimize_with_costs_and_refinement(
                &pools,
                &paths.candidates,
                &total,
                limits,
                refinement,
                &mut |a| {
                    price(
                        extract(a),
                        &a.gross_buy_amount,
                        a.route_amounts
                            .iter()
                            .map(|r| r.amounts.as_slice())
                            .collect(),
                    )
                },
            )
            .unwrap();
            let o = r.optimization;
            let plan = extract(&o.allocation);
            assert_eq!(o.allocation.gross_buy_amount, amount(table[&plan].gross));
            (r.ranking, plan, o.budget_exhausted, o.evaluations)
        };
        assert!(evaluations <= cap && seen.contains(&selected));
        assert_eq!(exhausted, cap < table.len());
        let net = |plan: &Plan| {
            let gross = table[plan].gross as i64;
            if out {
                gross + cost(plan) as i64
            } else {
                gross - cost(plan) as i64
            }
        };
        let values = seen.iter().map(net);
        let best = if out { values.min() } else { values.max() }.unwrap();
        assert_eq!(net(&selected), best);
        assert_eq!(rank.signed_objective_token_units, Some(best.to_string()));
        assert_eq!(
            rank.selected_cost_token_units,
            Some(amount(cost(&selected)))
        );
        if !exhausted {
            assert_eq!(seen.len(), table.len(), "prefix={prefix} out={out}");
            assert_eq!(
                best.unsigned_abs(),
                if per_route == 0 {
                    expected.0
                } else {
                    expected.1
                }
            );
            assert_eq!(selected.len() == splits, per_route == 0);
            assert_eq!(seen.iter().filter(|p| net(p) == best).count(), 1);
        }
    }
}

#[test]
fn ordered_three_way_splits_and_activation_fees_match_every_atomic_fill() {
    check(
        [(34, 161), (39, 113), (32, 195), (115, 258)],
        true,
        false,
        3,
        19,
        (117, 79),
    );
    check(
        [(180, 51), (192, 58), (137, 50), (159, 126)],
        false,
        true,
        3,
        8,
        (95, 118),
    );
}

#[test]
fn two_split_limit_still_compares_all_three_branches() {
    check(
        [(29, 90), (18, 151), (32, 107), (264, 632)],
        false,
        false,
        2,
        3,
        (138, 133),
    );
    check(
        [(70, 42), (93, 41), (114, 40), (322, 124)],
        true,
        true,
        2,
        45,
        (160, 249),
    );
}
