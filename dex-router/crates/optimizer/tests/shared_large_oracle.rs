//! An attainable reference at token scale, independent of the optimizer and
//! protocol math. The branches have identical prices and 3:4 liquidity, so
//! 3:4 equalizes their continuous marginal rates. It need not optimize the
//! full ordered trade, whose common V2 pair retains fees between fills.
use num_bigint::BigUint;
use std::time::{Duration, Instant};
use xone_domain::{protocols::V2State, Amount, Pool, Snapshot};
use xone_optimizer::{
    exact_out, optimize_with_costs_and_refinement, OptimizationExecution, OptimizationLimits,
    RefinementExecution,
};
use xone_routing::{Budget, Edge, Graph, SearchExecution};

const UNIT: u128 = 10u128.pow(18);
const TOTAL: u128 = 97 * UNIT + 17;
const BRANCH: [u128; 2] = [300 * UNIT, 400 * UNIT];

fn amount(n: u128) -> Amount {
    Amount(n.into())
}

fn pools(out: bool, scale: u128) -> Vec<Pool> {
    let base: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let shared = if out {
        (1000 * scale, 1000 * UNIT)
    } else {
        (1000 * UNIT, 1000 * scale)
    };
    [(BRANCH[0], BRANCH[0]), (BRANCH[1], BRANCH[1]), shared]
        .into_iter()
        .enumerate()
        .map(|(i, (x, y))| {
            let mut pool = base.pools[0].clone();
            let from = if (i == 2) == out { 1 } else { 2 };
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

// The first 32 paths share both end pools. Only the last path can be
// paired with them after stripping the common suffix or prefix.
const OVERLAPPING: usize = 32;

fn add_middle_pairs(pools: &mut Vec<Pool>, out: bool) {
    for branch in 0..2 {
        let mut middle = pools[branch].clone();
        let token = format!("0x{:040x}", 4 + branch);
        if out {
            pools[branch].token0 = token.clone();
            middle.token1 = token;
        } else {
            pools[branch].token1 = token.clone();
            middle.token0 = token;
        }
        let count = if branch == 0 { OVERLAPPING } else { 1 };
        for _ in 0..count {
            middle.pool_id = format!("0x{:040x}", pools.len() + 10);
            pools.push(middle.clone());
        }
    }
}

fn replay(out: bool, scale: u128, plan: &[(usize, u128)], dense: bool) -> u128 {
    // Keep the specified side first, reversing the ledger for ExactOut.
    let mut common = (1000 * UNIT, 1000 * scale);
    let mut gross = 0;
    let swap = |(x, y): (u128, u128), q: u128| -> u128 {
        let numerator = BigUint::from(q) * y;
        if out {
            let d = (x - q) * 997;
            ((numerator * 1000u32 + (d - 1)) / d).try_into().unwrap()
        } else {
            (numerator * 997u32 / (1000 * x + 997 * q))
                .try_into()
                .unwrap()
        }
    };
    for &(branch, specified) in plan {
        let pair = (BRANCH[branch], BRANCH[branch]);
        let middle = swap(pair, specified);
        let middle = if dense { swap(pair, middle) } else { middle };
        let q = swap(common, middle);
        gross += q;
        // The next fill sees the full payment including the retained fee.
        common = if out {
            (common.0 - middle, common.1 + q)
        } else {
            (common.0 + middle, common.1 - q)
        };
    }
    gross
}

fn check(out: bool, scale: u128, first: usize, dense: bool) {
    let mut pools = pools(out, scale);
    if dense {
        add_middle_pairs(&mut pools, out);
    }
    let graph = Graph::build(&pools).unwrap();
    let (sell, buy) = (format!("0x{:040x}", 1), format!("0x{:040x}", 3));
    let total = amount(TOTAL);
    let budget = Budget {
        split_parts: 4,
        max_hops: if dense { 3 } else { 2 },
        max_candidates: if dense { 64 } else { 8 },
        max_expansions: if dense { 4096 } else { 256 },
    };
    let limits = OptimizationLimits {
        parts: 4,
        max_splits: 2,
        max_evaluations: if dense { 64 } else { 16 },
    };
    let refinement = RefinementExecution {
        execution: OptimizationExecution {
            budget: None,
            funds: None,
        },
        refine_until: Instant::now() + Duration::from_secs(30),
    };
    let branch = |edges: &[Edge]| {
        assert_eq!(edges.len(), budget.max_hops);
        let last = edges.len() - 1;
        assert_eq!(edges[if out { 0 } else { last }].pool_id, pools[2].pool_id);
        let id = &edges[if out { last } else { 0 }].pool_id;
        pools[..2].iter().position(|p| &p.pool_id == id).unwrap()
    };
    let key = |edges: &[Edge], q: &Amount| (branch(edges), u128::try_from(&q.0).unwrap());
    let verify_order = |ids: Vec<usize>| {
        assert_eq!(ids.len(), OVERLAPPING + 1);
        assert!(ids[..OVERLAPPING].iter().all(|&id| id == 0));
        assert_eq!(ids[OVERLAPPING], 1);
    };
    // Charge an extra token for one execution order. Flip it between cases
    // so that keeping only the best gross order cannot pass both checks.
    let cost = |branch: usize| amount(scale / 100 + if branch == first { 0 } else { scale });
    let (plan, gross, rank, evaluations, exhausted) = if out {
        let mut paths = xone_routing::exact_out::search(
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
        if dense {
            paths.candidates.sort_by_key(|p| branch(&p.edges));
            verify_order(paths.candidates.iter().map(|p| branch(&p.edges)).collect());
        }
        let extract = |a: &exact_out::ExactOutAllocation| {
            a.routes
                .iter()
                .map(|r| key(&r.edges, &r.amount_out))
                .collect::<Vec<_>>()
        };
        let result = exact_out::optimize_with_costs_and_refinement(
            &pools,
            &paths.candidates,
            &total,
            &amount(200 * scale),
            limits,
            refinement,
            &mut |a| Ok(Some(cost(extract(a)[0].0))),
        )
        .unwrap();
        let o = result.optimization;
        (
            extract(&o.allocation),
            o.allocation.required_input,
            result.ranking,
            o.evaluations,
            o.budget_exhausted,
        )
    } else {
        let mut paths = xone_routing::search(&graph, &pools, &sell, &buy, &total, budget).unwrap();
        if dense {
            paths.candidates.sort_by_key(|p| branch(&p.edges));
            verify_order(paths.candidates.iter().map(|p| branch(&p.edges)).collect());
        }
        let extract = |a: &xone_optimizer::Allocation| {
            a.routes
                .iter()
                .map(|r| key(&r.path.edges, &r.amount_in))
                .collect::<Vec<_>>()
        };
        let result = optimize_with_costs_and_refinement(
            &pools,
            &paths.candidates,
            &total,
            limits,
            refinement,
            &mut |a| Ok(Some(cost(extract(a)[0].0))),
        )
        .unwrap();
        let o = result.optimization;
        (
            extract(&o.allocation),
            o.allocation.gross_buy_amount,
            result.ranking,
            o.evaluations,
            o.budget_exhausted,
        )
    };
    assert!(exhausted && evaluations <= limits.max_evaluations);
    assert_eq!(plan.len(), 2);
    assert_eq!((plan[0].0, plan[1].0), (first, 1 - first));
    assert_eq!(plan[0].1 + plan[1].1, TOTAL);
    assert!(plan.iter().all(|&(_, n)| n > u128::from(u64::MAX)));
    let actual = replay(out, scale, &plan, dense);
    assert_eq!(gross, amount(actual));
    assert_eq!(rank.selected_cost_token_units, Some(cost(first)));
    let net = if out {
        actual + scale / 100
    } else {
        actual - scale / 100
    };
    assert_eq!(rank.signed_objective_token_units, Some(net.to_string()));
    let mut witness = [(0, TOTAL * 3 / 7), (1, TOTAL - TOTAL * 3 / 7)];
    witness.swap(0, first);
    let target = replay(out, scale, &witness, dense);
    assert!(
        if out {
            actual <= target + 3
        } else {
            actual + 3 >= target
        },
        "out={out} scale={scale} actual={actual} target={target} plan={plan:?}"
    );
}

#[test]
fn shared_suffix_exact_in_prices_both_orders_above_u64() {
    check(false, UNIT, 0, false);
    check(false, 1_000_000, 1, false);
}

#[test]
fn shared_prefix_exact_out_prices_both_orders_above_u64() {
    check(true, UNIT, 0, false);
    check(true, 1_000_000, 1, false);
}

#[test]
fn dense_conflicts_preserve_the_last_independent_branch_in_both_directions() {
    check(false, UNIT, 0, true);
    check(true, UNIT, 1, true);
}
