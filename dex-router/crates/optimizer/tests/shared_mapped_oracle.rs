//! The specified amount goes through the common V2 pool first in the
//! calculation direction. A 3:4 branch split therefore applies to the
//! intermediate token, not the user's sell amount or buy target.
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
const COMMON: u128 = 1000 * UNIT;
const DEPTH: [u128; 2] = [300, 400];

fn amount(n: u128) -> Amount {
    Amount(n.into())
}

fn pools(out: bool, scale: u128) -> Vec<Pool> {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut pairs = DEPTH.map(|n| (n * UNIT, n * scale)).to_vec();
    pairs.push((COMMON, COMMON));
    pairs
        .into_iter()
        .enumerate()
        .map(|(i, (x, y))| {
            let mut pool = snapshot.pools[0].clone();
            let from = if (i == 2) != out { 1 } else { 2 };
            pool.pool_id = format!("0x{:040x}", i + 10);
            pool.token0 = format!("0x{from:040x}");
            pool.token1 = format!("0x{:040x}", from + 1);
            pool.reserve0 = amount(if out { y } else { x });
            pool.reserve1 = amount(if out { x } else { y });
            pool.v2 = Some(V2State {
                swap: None,
                factory: format!("0x{}", "44".repeat(20)),
                code_sha256: "aa".repeat(32),
            });
            pool
        })
        .collect()
}

// x is the specified reserve, y the counter reserve. Use full-width
// products, rounding payments up and proceeds down at every hop.
fn swap(out: bool, x: u128, y: u128, q: u128) -> u128 {
    let numerator = BigUint::from(q) * y;
    let result = if out {
        let d = (x - q) * 997;
        (numerator * 1000u32 + (d - 1)) / d
    } else {
        numerator * 997u32 / (x * 1000 + q * 997)
    };
    result.try_into().unwrap()
}

fn replay(out: bool, scale: u128, first: usize, q: u128) -> [[Amount; 3]; 2] {
    let (mut x, mut y) = (COMMON, COMMON);
    [(first, q), (1 - first, TOTAL - q)].map(|(branch, specified)| {
        let middle = swap(out, x, y, specified);
        (x, y) = if out {
            (x - specified, y + middle)
        } else {
            (x + specified, y - middle)
        };
        let n = DEPTH[branch];
        let counter = swap(out, n * UNIT, n * scale, middle);
        let mut trace = [amount(specified), amount(middle), amount(counter)];
        if out {
            trace.reverse();
        }
        trace
    })
}

fn check(out: bool, scale: u128, first: usize) {
    let pools = pools(out, scale);
    let graph = Graph::build(&pools).unwrap();
    let (sell, buy) = (format!("0x{:040x}", 1), format!("0x{:040x}", 3));
    let total = amount(TOTAL);
    let budget = Budget {
        split_parts: 4,
        max_hops: 2,
        max_candidates: 8,
        max_expansions: 256,
    };
    let limits = OptimizationLimits {
        parts: 4,
        max_splits: 2,
        max_evaluations: 16,
    };
    let refinement = RefinementExecution {
        execution: OptimizationExecution {
            budget: None,
            funds: None,
        },
        refine_until: Instant::now() + Duration::from_secs(30),
    };
    let branch = |edges: &[Edge]| {
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[usize::from(out)].pool_id, pools[2].pool_id);
        let id = &edges[usize::from(!out)].pool_id;
        pools[..2].iter().position(|p| &p.pool_id == id).unwrap()
    };
    // Make the preferred first branch observable even when gross ranking
    // alone would have selected the opposite execution order.
    let cost = |id| amount(scale / 100 + if id == first { 0 } else { scale });
    let (order, traces, gross, rank, evaluations, exhausted) = if out {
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
        let cap = amount(200 * scale);
        let result = exact_out::optimize_with_costs_and_refinement(
            &pools,
            &paths.candidates,
            &total,
            &cap,
            limits,
            refinement,
            &mut |a| Ok(Some(cost(branch(&a.routes[0].edges)))),
        )
        .unwrap();
        let o = result.optimization;
        let a = o.allocation;
        assert_eq!(&a.required_input.0 + &a.unused_input_budget.0, cap.0);
        assert_eq!(a.target_output, total);
        (
            a.routes
                .iter()
                .map(|r| branch(&r.edges))
                .collect::<Vec<_>>(),
            a.routes.into_iter().map(|r| r.amounts).collect::<Vec<_>>(),
            a.required_input,
            result.ranking,
            o.evaluations,
            o.budget_exhausted,
        )
    } else {
        let paths = xone_routing::search(&graph, &pools, &sell, &buy, &total, budget).unwrap();
        let result = optimize_with_costs_and_refinement(
            &pools,
            &paths.candidates,
            &total,
            limits,
            refinement,
            &mut |a| Ok(Some(cost(branch(&a.routes[0].path.edges)))),
        )
        .unwrap();
        let o = result.optimization;
        let a = o.allocation;
        assert_eq!(a.sell_amount, total);
        assert_eq!(a.refund, amount(0));
        (
            a.routes
                .iter()
                .map(|r| branch(&r.path.edges))
                .collect::<Vec<_>>(),
            a.route_amounts
                .into_iter()
                .map(|r| r.amounts)
                .collect::<Vec<_>>(),
            a.gross_buy_amount,
            result.ranking,
            o.evaluations,
            o.budget_exhausted,
        )
    };
    assert!(exhausted && evaluations <= limits.max_evaluations);
    assert_eq!(order, [first, 1 - first]);
    let specified = if out { 2 } else { 0 };
    let q = u128::try_from(&traces[0][specified].0).unwrap();
    assert!(q > u128::from(u64::MAX) && TOTAL - q > u128::from(u64::MAX));
    let ledger = replay(out, scale, first, q);
    assert_eq!(traces, ledger.map(Vec::from));
    let price = |q| {
        let rows = replay(out, scale, first, q);
        let i = 2 - specified;
        u128::try_from(&rows[0][i].0 + &rows[1][i].0).unwrap()
    };
    let actual = price(q);
    assert_eq!(gross, amount(actual));
    assert_eq!(rank.selected_cost_token_units, Some(cost(first)));
    let net = if out {
        actual + scale / 100
    } else {
        actual - scale / 100
    };
    assert_eq!(rank.signed_objective_token_units, Some(net.to_string()));

    // Equal-price branches have equal marginal rates at 3:4. Invert the
    // first fill, then reprice the second on the updated common pool.
    // This witness is attainable, without assuming the shared fill is linear.
    let middle = swap(out, COMMON, COMMON, TOTAL) * DEPTH[first] / DEPTH.iter().sum::<u128>();
    let witness = price(swap(!out, COMMON, COMMON, middle));
    let naive = price(TOTAL * DEPTH[first] / DEPTH.iter().sum::<u128>());
    eprintln!("mapped out={out} scale={scale} first={first} actual={actual} witness={witness} naive={naive} q={q} evaluations={evaluations}");
    assert!(if out {
        witness < naive && actual <= witness
    } else {
        witness > naive && actual >= witness
    });
}

#[test]
fn exact_in_common_prefix_maps_both_orders() {
    check(false, UNIT, 0);
    check(false, 1_000_000, 1);
}

#[test]
fn exact_out_common_suffix_maps_both_orders() {
    check(true, UNIT, 0);
    check(true, 1_000_000, 1);
}
