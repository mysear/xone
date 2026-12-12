//! A direct pool competes with a shared pool followed by two branches.
//! The first split has no common branch endpoint. Mirror the graph for
//! ExactOut so that the same decision occurs in reverse settlement.
use xone_domain::{protocols::V2State, v2_swap, Amount, Pool, Snapshot};
use xone_optimizer::{
    evaluate_allocation, exact_out,
    shared_v2::{dag, SearchStats, SharedFlowQuote, BRANCH_EVALUATIONS},
    AllocatedRoute,
};
use xone_routing::{Edge, Funds, PathQuote};

const TOTAL: u64 = 4096;
const DIRECT: u64 = 2400;
const SHARED: u64 = 8400;
const DEEPER_RIGHT: u64 = 14_000;
const CAP: u64 = 5_000_000;
// A distinct token pair on the longer branch avoids duplicate pairs in
// one V2 factory. For 0 < q < N, q*(N-q) <= N²/4 < Y-N. Hence the integer
// output floor(q*Y/(Y-N+q)) and input floor(q*(Y-N)/(Y-q))+1 both equal q.
const N: u64 = 2_000_000_000;
const X: u64 = 997 * 10_000_000_000_000_000;
const Y: u64 = 1000 * 10_000_000_000_000_000 + N;

fn amount(n: u64) -> Amount {
    Amount(n.into())
}

fn address(id: usize) -> String {
    format!("0x{id:040x}")
}

fn pools(out: bool, right_depth: u64) -> Vec<Pool> {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let block = &snapshot.reference.block;
    [
        (1, 4, DIRECT, 100 * DIRECT),
        (1, 2, SHARED, SHARED),
        (2, 4, SHARED, 100 * SHARED),
        (2, 3, right_depth, 100 * right_depth),
        (3, 4, X, Y),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (a, b, x, y))| {
        let mut pool = snapshot.pools[0].clone();
        let (a, b, x, y) = if out {
            if i == 4 {
                (5 - b, 5 - a, X, Y)
            } else {
                (5 - b, 5 - a, y, x)
            }
        } else {
            (a, b, x, y)
        };
        pool.protocol = v2_swap::PROFILE.into();
        pool.adapter_version = v2_swap::ADAPTER.into();
        pool.pool_id = address(10 + i);
        pool.token0 = address(a);
        pool.token1 = address(b);
        pool.reserve0 = amount(x);
        pool.reserve1 = amount(y);
        pool.v2 = Some(V2State {
            factory: address(20),
            code_sha256: v2_swap::PAIR_CODE_SHA256.into(),
            swap: Some(v2_swap::V2SwapState {
                raw_balance0: amount(x),
                raw_balance1: amount(y),
                block_timestamp_last: 0,
                price0_cumulative_last: Amount::zero(),
                price1_cumulative_last: Amount::zero(),
                unlocked: true,
                factory_code_sha256: v2_swap::FACTORY_CODE_SHA256.into(),
                bank_block_number: block.number_or_slot,
                bank_block_hash: block.hash.clone(),
                bank_unix_timestamp: block.timestamp_ms / 1000,
            }),
        });
        pool.validate().unwrap();
        pool
    })
    .collect()
}

// Independent V2 integer arithmetic. The specified side comes first in
// both directions. ExactOut follows the router's floor + 1 convention.
fn swap(out: bool, q: u64, x: u64, y: u64) -> u64 {
    let [q, x, y] = [q, x, y].map(u128::from);
    let result = if out {
        q * 1000 * y / ((x - q) * 997) + 1
    } else {
        q * 997 * y / (1000 * x + q * 997)
    };
    u64::try_from(result).unwrap()
}

// Enumerate both integer splits, including every way to distribute an
// odd intermediate balance. Every edge in this fixed topology must trade.
fn optimum(out: bool, right_depth: u64) -> u64 {
    let max_mid = swap(out, TOTAL - 1, SHARED, SHARED);
    assert!(max_mid < SHARED && max_mid < right_depth);
    let left_cost: Vec<_> = (0..=max_mid)
        .map(|q| swap(out, q, SHARED, 100 * SHARED))
        .collect();
    let right_cost: Vec<_> = (0..=max_mid)
        .map(|q| {
            let pay = swap(out, q, right_depth, 100 * right_depth);
            if q > 0 {
                assert!(pay < N);
                let extra = if out {
                    swap(true, pay, Y, X)
                } else {
                    swap(false, pay, X, Y)
                };
                assert_eq!(pay, extra);
            }
            pay
        })
        .collect();
    let mut best = if out { u64::MAX } else { 0 };
    for direct in 1..TOTAL {
        if out && direct >= DIRECT {
            continue;
        }
        let bypass = swap(out, direct, DIRECT, 100 * DIRECT);
        let mid = swap(out, TOTAL - direct, SHARED, SHARED) as usize;
        for left in 1..mid {
            let value = bypass + left_cost[left] + right_cost[mid - left];
            if out {
                if value <= CAP {
                    best = best.min(value);
                }
            } else {
                best = best.max(value);
            }
        }
    }
    best
}

fn check(out: bool, flow: &SharedFlowQuote, pools: &[Pool], right_depth: u64, stats: SearchStats) {
    assert_eq!(stats.integer_replays, 0);
    assert!((1..=32).contains(&stats.refinement_replays));
    assert!(stats.branch_evaluations <= BRANCH_EVALUATIONS);
    assert_eq!(flow.steps.len(), 5);
    let [direct, common, left, right, extra] = std::array::from_fn(|i| {
        let pool = &pools[i];
        let step = flow
            .steps
            .iter()
            .find(|s| s.edges[0].pool_id == pool.pool_id)
            .unwrap();
        assert_eq!(step.edges.len(), 1);
        let (q, pay, x, y) = if out {
            (
                &step.amount_out,
                &step.amount_in,
                &pool.reserve1,
                &pool.reserve0,
            )
        } else {
            (
                &step.amount_in,
                &step.amount_out,
                &pool.reserve0,
                &pool.reserve1,
            )
        };
        let units = |n: &Amount| u64::try_from(&n.0).unwrap();
        assert!(units(q) > 0);
        assert_eq!(units(pay), swap(out, units(q), units(x), units(y)));
        (units(q), units(pay))
    });
    assert_eq!(direct.0 + common.0, TOTAL);
    assert_eq!(common.1, left.0 + right.0);
    assert_eq!(extra, (right.1, right.1));
    let actual = direct.1 + left.1 + extra.1;
    let best = optimum(out, right_depth);
    eprintln!(
        "exact_out={out} right_depth={right_depth} actual={actual} exhaustive={best} gap={} {stats:?}",
        actual.abs_diff(best)
    );
    if out {
        assert_eq!(flow.buy_amount, amount(TOTAL));
        assert_eq!(flow.sell_amount, amount(actual));
        assert!(actual <= CAP && actual >= best);
    } else {
        assert_eq!(flow.sell_amount, amount(TOTAL));
        assert_eq!(flow.buy_amount, amount(actual));
        assert!(actual <= best);
    }
    assert_eq!(actual, best);
    if right_depth == DEEPER_RIGHT {
        // With unequal depths the best second fork is far from 50/50.
        assert!(right.0 > left.0);
    }
}

fn routes(pools: &[Pool], out: bool) -> Vec<(Vec<Edge>, Amount)> {
    let edge = |i: usize| Edge {
        orca_two_hop: false,
        pool_id: pools[i].pool_id.clone(),
        protocol: pools[i].protocol.clone(),
        zero_for_one: true,
        from_token: None,
        to: pools[i].token1.clone(),
    };
    let mut routes = vec![(vec![edge(0)], amount(TOTAL / 2))];
    for i in [2, 3] {
        let mut edges = vec![edge(1), edge(i)];
        if i == 3 {
            edges.push(edge(4));
        }
        if out {
            edges.reverse();
        }
        routes.push((edges, amount(TOTAL / 4)));
    }
    routes
}

fn check_exact_in(right_depth: u64) {
    let pools = pools(false, right_depth);
    let proposals = routes(&pools, false)
        .into_iter()
        .map(|(edges, amount_in)| AllocatedRoute {
            path: PathQuote {
                tokens: std::iter::once(address(1))
                    .chain(edges.iter().map(|e| e.to.clone()))
                    .collect(),
                edges,
                amount_in: amount_in.clone(),
                amount_out: Amount::zero(),
            },
            amount_in,
            amount_out: Amount::zero(),
        })
        .collect::<Vec<_>>();
    let basis = evaluate_allocation(&pools, &proposals, &Amount::zero()).unwrap();
    let (flow, stats) = dag::quote_exact_in_with_stats(&pools, &basis, &|| true);
    let flow = flow.unwrap();
    check(false, &flow, &pools, right_depth, stats);
    assert_eq!(
        dag::replay_candidate_exact_in(&pools, &basis, &flow),
        Some(flow)
    );
}

fn check_exact_out(right_depth: u64) {
    let pools = pools(true, right_depth);
    let proposals = routes(&pools, true)
        .into_iter()
        .map(|(edges, amount_out)| exact_out::ExactOutProposal { edges, amount_out })
        .collect::<Vec<_>>();
    let funds = Funds {
        sender: &address(8),
        recipient: &address(9),
    };
    let basis =
        exact_out::evaluate_allocation(&pools, &proposals, &amount(TOTAL), &amount(CAP), funds)
            .unwrap();
    let (flow, stats) = dag::quote_exact_out_with_stats(&pools, &basis, funds, &|| true);
    let flow = flow.unwrap();
    check(true, &flow, &pools, right_depth, stats);
    assert_eq!(
        dag::replay_candidate_exact_out(&pools, &basis, funds, &flow),
        Some(flow)
    );
}

#[test]
fn exact_in_refines_the_split_before_the_second_fork() {
    check_exact_in(SHARED);
}

#[test]
fn exact_out_refines_the_split_after_the_first_join() {
    check_exact_out(SHARED);
}

#[test]
fn exact_in_refines_unequal_branches() {
    check_exact_in(DEEPER_RIGHT);
}

#[test]
fn exact_out_refines_unequal_branches() {
    check_exact_out(DEEPER_RIGHT);
}

#[test]
fn exact_out_recovers_a_skewed_split_under_a_tight_input_cap() {
    let mut pools = pools(true, SHARED);
    let branch = (100_000_000_000_000, 10_000_000_000);
    for (pool, (x, y)) in pools
        .iter_mut()
        .zip([(88_000_000, 176), (99_700, 2_024), branch, branch])
    {
        pool.reserve0 = amount(x);
        pool.reserve1 = amount(y);
        let state = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
        state.raw_balance0 = amount(x);
        state.raw_balance1 = amount(y);
        pool.validate().unwrap();
    }
    let proposals = routes(&pools, true)
        .into_iter()
        .zip([100, 500, 500])
        .map(|((edges, _), q)| exact_out::ExactOutProposal {
            edges,
            amount_out: amount(q),
        })
        .collect::<Vec<_>>();
    let funds = Funds {
        sender: &address(8),
        recipient: &address(9),
    };
    // Obtain a valid ordered topology first, then require a cheaper
    // merged solution. Neither the seed nor the half-step fits.
    let mut basis = exact_out::evaluate_allocation(
        &pools,
        &proposals,
        &amount(1100),
        &amount(2_000_000_000),
        funds,
    )
    .unwrap();
    basis.input_budget = amount(1_091_500_000);
    assert!(basis.required_input > basis.input_budget);

    // The small donor's eighth-step is floor((100-1)/8) = 12.
    let mid = swap(true, 1100 - 88, 2024, 99_700);
    assert_eq!(mid, 100_001);
    let left = swap(true, mid / 2, branch.1, branch.0);
    let right = swap(true, mid - mid / 2, branch.1, branch.0);
    assert_eq!(swap(true, right, Y, X), right);
    let witness = amount(swap(true, 88, 176, 88_000_000) + left + right);
    assert!(witness <= basis.input_budget);
    let flow = dag::quote_exact_out(&pools, &basis, funds).unwrap();
    assert_eq!(flow.buy_amount, amount(1100));
    assert!(flow.sell_amount <= witness);
    assert_eq!(
        dag::replay_candidate_exact_out(&pools, &basis, funds, &flow),
        Some(flow)
    );
}
