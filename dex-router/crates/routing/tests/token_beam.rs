use std::{
    collections::BTreeMap,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use xone_domain::{v2_swap, Amount, Pool};
use xone_routing::{exact_out, Budget, Funds, Graph, SearchControl, SearchExecution};

const SELL: &str = "0x0000000000000000000000000000000000000001";
const MID: &str = "0x0000000000000000000000000000000000000002";
const BUY: &str = "0x0000000000000000000000000000000000000003";
const FUNDS: Funds<'_> = Funds {
    sender: "0x000000000000000000000000000000000000dead",
    recipient: "0x000000000000000000000000000000000000beef",
};

fn pool(id: u8, token0: &str, token1: &str, reserve1: u64) -> Pool {
    pool_with_reserves(id, token0, token1, 1_000_000, reserve1)
}

fn pool_with_reserves(id: u8, token0: &str, token1: &str, reserve0: u64, reserve1: u64) -> Pool {
    serde_json::from_value(serde_json::json!({
        "chain_key": "evm:31337",
        "pool_id": format!("0x{id:040x}"),
        "protocol": v2_swap::PROFILE,
        "adapter_version": v2_swap::ADAPTER,
        "token0": token0,
        "token1": token1,
        "reserve0": reserve0.to_string(),
        "reserve1": reserve1.to_string(),
        "fee_numerator": 3,
        "fee_denominator": 1000,
        "token_behavior": "standard",
        "v2": {
            "factory": "0x00000000000000000000000000000000000000fa",
            "code_sha256": v2_swap::PAIR_CODE_SHA256,
            "swap": {
                "raw_balance0": reserve0.to_string(),
                "raw_balance1": reserve1.to_string(),
                "block_timestamp_last": 999,
                "price0_cumulative_last": "0",
                "price1_cumulative_last": "0",
                "unlocked": true,
                "factory_code_sha256": v2_swap::FACTORY_CODE_SHA256,
                "bank_block_number": 1,
                "bank_block_hash": format!("0x{:064x}", 1),
                "bank_unix_timestamp": 1000
            }
        }
    }))
    .unwrap()
}

fn shared_terminal_pools(reverse: bool) -> Vec<Pool> {
    let doc: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/multi-asset-state.json"
    ))
    .unwrap();
    let mut p: Pool = serde_json::from_value(doc["pools"][0].clone()).unwrap();
    let via = &p.multi_asset.as_ref().unwrap().assets[2].token;
    let small = 5_000_000_000_000_000_000;
    let large = 15_000_000_000_000_000_000;
    // P(A,B) and P(A,C) -> Q(C,B) share the first pool. In reverse,
    // Q(A,C) -> P(C,B) and P(A,B) instead share the last pool.
    let mut q = if reverse {
        pool_with_reserves(10, &p.token0, via, small, large)
    } else {
        pool_with_reserves(10, &p.token1, via, large, small)
    };
    p.chain_key = "evm:1".into();
    q.chain_key = p.chain_key.clone();
    vec![p, q]
}

fn shared_terminal_search(
    pools: &[Pool],
    reverse: bool,
    slots: usize,
    max_expansions: usize,
) -> (BTreeMap<Vec<String>, Amount>, bool) {
    let graph = Graph::build(pools).unwrap();
    let budget = Budget { max_hops: 2, max_expansions, max_candidates: 8, split_parts: 1 };
    let execution = SearchExecution {
        max_pools_per_hop: Some(slots),
        control: None,
        funds: None,
    };
    let endpoints = (pools[0].token0.as_str(), pools[0].token1.as_str());
    let amount = Amount(10_000_000_000_000_000u64.into());
    let cutoff = Instant::now() + Duration::from_secs(10);
    let ids = |edges: Vec<xone_routing::Edge>| {
        edges.into_iter().map(|e| e.pool_id).collect::<Vec<_>>()
    };
    if reverse {
        let cap = Amount(100_000_000_000_000_000u64.into());
        let result = exact_out::search_with_refinement_cutoff(
            &graph, pools, endpoints, (&amount, &cap), budget, execution, cutoff,
        ).unwrap();
        assert!(result.expansions <= max_expansions);
        let routes = result.candidates.into_iter().map(|p| {
            assert_eq!(p.output_target(), &amount);
            (ids(p.edges), p.amount_in)
        }).collect();
        (routes, result.pool_limit_hit)
    } else {
        let result = xone_routing::search_with_refinement_cutoff(
            &graph, pools, endpoints, &amount, budget, execution, cutoff,
        ).unwrap();
        assert!(result.expansions <= max_expansions);
        let routes = result.candidates.into_iter().map(|p| {
            assert_eq!(p.amount_in, amount);
            (ids(p.edges), p.amount_out)
        }).collect();
        (routes, result.pool_limit_hit)
    }
}

#[test]
fn shared_terminal_edges_do_not_consume_another_physical_pool_slot() {
    for reverse in [false, true] {
        let mut pools = shared_terminal_pools(reverse);
        let (single, limited) = shared_terminal_search(&pools, reverse, 1, 64);
        assert!(!limited);
        assert_eq!(single.len(), 2);
        let direct = vec![pools[0].pool_id.clone()];
        let mut via = vec![pools[0].pool_id.clone(), pools[1].pool_id.clone()];
        if reverse {
            via.reverse();
            assert!(single[&via] < single[&direct]);
        } else {
            assert!(single[&via] > single[&direct]);
        }
        assert_eq!(shared_terminal_search(&pools, reverse, 2, 64).0, single);

        // A distinct physical continuation requires a second slot.
        let token = format!("0x{:040x}", 4);
        for (id, endpoint) in [(11, pools[0].token0.clone()), (12, pools[0].token1.clone())] {
            let reserve = 5_000_000_000_000_000_000;
            let mut extra = pool_with_reserves(id, &endpoint, &token, reserve, reserve);
            extra.chain_key = pools[0].chain_key.clone();
            pools.push(extra);
        }
        assert_eq!(shared_terminal_search(&pools, reverse, 1, 64), (single.clone(), true));
        let (mut two, limited) = shared_terminal_search(&pools, reverse, 2, 64);
        assert!(!limited);
        assert!(two.remove(&vec![pools[2].pool_id.clone(), pools[3].pool_id.clone()]).is_some());
        assert_eq!(two, single);
    }
}

#[test]
fn exact_in_capacity_route_limit_is_disclosed_without_changing_the_atomic_result() {
    let pools = (10..139)
        .map(|id| pool_with_reserves(id, SELL, BUY, 1, 1_000_000))
        .collect::<Vec<_>>();
    let graph = Graph::build(&pools).unwrap();
    let result = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &Amount(100u32.into()),
        Budget { max_hops: 1, max_expansions: 1000, max_candidates: 128, split_parts: 2 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.candidates.len(), 128);
    let first = &result.candidates[0];
    assert_eq!(first.amount_in, Amount(100u32.into()));
    assert_eq!(first.amount_out, Amount(990_069u32.into()));
    assert_eq!(first.edges.len(), 1);
    assert_eq!(first.edges[0].pool_id, format!("0x{:040x}", 10u8));
    assert!(result.search_work_limit_hit);
    assert!(result.budget_exhausted);
}

#[test]
fn exact_out_capacity_route_limit_is_disclosed_for_parallel_shared_routes() {
    let middle = MID;
    let mut common = pool_with_reserves(10, SELL, middle, 1_000_000, 1_000_000);
    common.pool_id = format!("0x{:040x}", 1000u32);
    let mut pools = vec![common];
    for index in 0..129u32 {
        let mut terminal = pool_with_reserves(11, middle, BUY, 1_000_000, 1_000_000);
        terminal.pool_id = format!("0x{:040x}", 2000 + index);
        pools.push(terminal);
    }
    let graph = Graph::build(&pools).unwrap();
    let result = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&Amount(100u32.into()), &Amount(1000u32.into())),
        Budget { max_hops: 2, max_expansions: 1000, max_candidates: 256, split_parts: 2 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.candidates.len(), 129);
    assert_eq!(result.candidates[0].edges.len(), 2);
    assert_eq!(result.candidates[0].edges[0].pool_id, format!("0x{:040x}", 1000u32));
    assert_eq!(result.candidates[0].edges[1].pool_id, format!("0x{:040x}", 2000u32));
    assert_eq!(result.candidates[0].amount_in, Amount(102u32.into()));
    assert_eq!(result.candidates[0].amounts, vec![Amount(102u32.into()), Amount(101u32.into()), Amount(100u32.into())]);
    assert!(result.search_work_limit_hit);
    assert!(result.budget_exhausted);
}

#[test]
fn exact_in_128_capacity_routes_report_check_exhaustion_without_route_truncation() {
    let pools = (10..138)
        .map(|id| pool_with_reserves(id, SELL, BUY, 1, 1_000_000))
        .collect::<Vec<_>>();
    let graph = Graph::build(&pools).unwrap();
    let result = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &Amount(100u32.into()),
        Budget { max_hops: 1, max_expansions: 1000, max_candidates: 128, split_parts: 2 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.candidates.len(), 128);
    assert!(result.search_work_limit_hit);
    assert!(result.budget_exhausted);
}

#[test]
fn exact_out_128_capacity_routes_report_check_exhaustion_without_route_truncation() {
    let mut common = pool_with_reserves(10, SELL, MID, 1_000_000, 1_000_000);
    common.pool_id = format!("0x{:040x}", 1000u32);
    let mut pools = vec![common];
    for index in 0..128u32 {
        let mut terminal = pool_with_reserves(11, MID, BUY, 1_000_000, 1_000_000);
        terminal.pool_id = format!("0x{:040x}", 2000 + index);
        pools.push(terminal);
    }
    let graph = Graph::build(&pools).unwrap();
    let result = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&Amount(100u32.into()), &Amount(1000u32.into())),
        Budget { max_hops: 2, max_expansions: 1000, max_candidates: 256, split_parts: 2 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.candidates.len(), 128);
    assert!(result.search_work_limit_hit);
    assert!(result.budget_exhausted);
}

#[test]
fn exact_in_small_capacity_search_has_no_disclosure() {
    let pools = vec![
        pool_with_reserves(10, SELL, BUY, 1, 1_000_000),
        pool_with_reserves(11, SELL, BUY, 1, 999_000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let result = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &Amount(100u32.into()),
        Budget { max_hops: 1, max_expansions: 1000, max_candidates: 8, split_parts: 2 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(!result.search_work_limit_hit);
    assert!(!result.budget_exhausted);
}

#[test]
fn exact_out_small_capacity_search_has_no_disclosure() {
    let pools = vec![
        pool_with_reserves(10, SELL, BUY, 1_000_000, 1_000_000),
        pool_with_reserves(11, SELL, BUY, 1_000_000, 999_000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let result = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&Amount(100u32.into()), &Amount(1_000u32.into())),
        Budget { max_hops: 1, max_expansions: 1000, max_candidates: 8, split_parts: 2 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(!result.search_work_limit_hit);
    assert!(!result.budget_exhausted);
}

#[test]
fn competing_multi_asset_pools_still_share_the_expansion_and_final_slot_limits() {
    for reverse in [false, true] {
        let mut pools = shared_terminal_pools(reverse);
        let mut other = pools[0].clone();
        other.pool_id = format!("0x{:040x}", 6);
        // Vault pool ID = 20-byte address, 2-byte specialization, 10-byte nonce.
        other.multi_asset.as_mut().unwrap().pool_id = format!("{}0001{:020x}", other.pool_id, 2);
        pools.push(other);

        // Both direct edges must be priced before any continuation.
        let (direct, limited) = shared_terminal_search(&pools, reverse, 2, 2);
        assert!(!limited);
        assert_eq!(direct.len(), 2);
        assert!(direct.keys().all(|ids| ids.len() == 1));

        let (single, limited) = shared_terminal_search(&pools, reverse, 1, 64);
        assert!(limited);
        assert_eq!(single.len(), 2);
        let winner = single.keys().find(|ids| ids.len() == 1).unwrap();
        assert!(direct.contains_key(winner));
        let via = single.keys().find(|ids| ids.len() == 2).unwrap();
        assert_eq!(via[usize::from(reverse)], winner[0]);
        assert_eq!(via[usize::from(!reverse)], pools[1].pool_id);
    }
}

// Each intermediate token has its own pair on either side. The three
// indirect routes beat the direct pool on gross amounts in both modes.
fn final_limit_search(
    slots: usize,
    parts: usize,
    cap: u64,
) -> (xone_routing::SearchResult, exact_out::ExactOutSearchResult) {
    let mut pools = vec![pool(10, SELL, BUY, 1_000_000)];
    for i in 0..3u8 {
        let middle = format!("0x{:040x}", 4 + i);
        pools.push(pool(11 + 2 * i, SELL, &middle, 1_000_000));
        pools.push(pool_with_reserves(
            12 + 2 * i,
            BUY,
            &middle,
            1_016_000 + u64::from(i) * 1000,
            1_000_000,
        ));
    }
    limited_route_search(&pools, 4, slots, parts, cap)
}

#[test]
fn oversized_fee_batch_preserves_gross_winners_in_both_directions() {
    let pools: Vec<_> = (0..=xone_routing::MAX_FEE_PROBE_PATHS)
        .map(|i| {
            let mut p = pool(u8::try_from(10 + i).unwrap(), SELL, BUY, 1_000_000 + i as u64 * 1000);
            p.v2.as_mut().unwrap().factory = format!("0x{:040x}", 250 + i);
            p
        })
        .collect();
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        max_candidates: 1,
        split_parts: 1,
        max_hops: 1,
        max_expansions: 256,
    };
    let execution = || SearchExecution {
        max_pools_per_hop: None,
        control: None,
        funds: Some(FUNDS),
    };
    let cutoff = Instant::now() + Duration::from_secs(10);
    let amount = Amount(10_000u64.into());
    let mut sell_callbacks = 0;
    let sell = xone_routing::search_with_candidate_costs(
        &graph, &pools, (SELL, BUY), &amount, budget, execution(), cutoff, |_| None,
        &mut |batch| {
            sell_callbacks += 1;
            assert_eq!(batch.len(), xone_routing::MAX_FEE_PROBE_PATHS);
            let gross_winner = batch
                .iter()
                .max_by(|left, right| left.amount_out.cmp(&right.amount_out))
                .unwrap();
            let penalty = Amount(gross_winner.amount_out.0.clone() + 1u32);
            Ok(Some(
                batch
                    .iter()
                    .map(|quote| {
                        if quote.edges == gross_winner.edges {
                            penalty.clone()
                        } else {
                            Amount::zero()
                        }
                    })
                    .collect(),
            ))
        },
    )
    .unwrap();
    let mut buy_callbacks = 0;
    let buy = exact_out::search_with_candidate_costs(
        &graph, &pools, (SELL, BUY), (&amount, &Amount(20_000u64.into())),
        budget, execution(), cutoff, |_| None,
        &mut |batch| {
            buy_callbacks += 1;
            assert_eq!(batch.len(), xone_routing::MAX_FEE_PROBE_PATHS);
            let gross_winner = batch
                .iter()
                .min_by(|left, right| left.amount_in.cmp(&right.amount_in))
                .unwrap();
            let penalty = Amount(gross_winner.amount_in.0.clone() + 1u32);
            Ok(Some(
                batch
                    .iter()
                    .map(|quote| {
                        if quote.edges == gross_winner.edges {
                            penalty.clone()
                        } else {
                            Amount::zero()
                        }
                    })
                    .collect(),
            ))
        },
    )
    .unwrap();
    assert_eq!(sell_callbacks, 1);
    assert_eq!(buy_callbacks, 1);
    assert!(sell.fee_probe_path_limit_hit && !sell.fee_probe_deadline_hit);
    assert!(buy.fee_probe_path_limit_hit && !buy.fee_probe_deadline_hit);
    let gross_best = &pools.last().unwrap().pool_id;
    let net_best = &pools[pools.len() - 2].pool_id;
    assert_ne!(&sell.candidates[0].edges[0].pool_id, gross_best);
    assert_eq!(&sell.candidates[0].edges[0].pool_id, net_best);
    assert_ne!(&buy.candidates[0].edges[0].pool_id, gross_best);
    assert_eq!(&buy.candidates[0].edges[0].pool_id, net_best);

    let plain = xone_routing::search_with_refinement_cutoff(
        &graph, &pools, (SELL, BUY), &amount, budget, execution(), cutoff,
    )
    .unwrap();
    assert!(!plain.fee_probe_path_limit_hit && !plain.fee_probe_deadline_hit);
}

#[test]
fn exact_in_before_pruning_prices_full_paths_only_and_keeps_gross_fallback() {
    let mut pools = vec![
        pool(10, SELL, BUY, 1_020_000),
        pool(11, SELL, BUY, 1_010_000),
        pool(12, SELL, BUY, 1_000_000),
    ];
    for (index, pool) in pools.iter_mut().enumerate() {
        pool.v2.as_mut().unwrap().factory = format!("0x{:040x}", 250 + index);
    }
    let graph = Graph::build(&pools).unwrap();
    let amount = Amount(10_000u64.into());
    let run = |slots, limit, priced: bool| {
        let mut called = false;
        let result = xone_routing::search_with_candidate_costs(
            &graph,
            &pools,
            (SELL, BUY),
            &amount,
            Budget {
                max_candidates: slots,
                split_parts: 1,
                max_hops: 1,
                max_expansions: 256,
            },
            SearchExecution {
                max_pools_per_hop: limit,
                control: None,
                funds: Some(FUNDS),
            },
            Instant::now() + Duration::from_secs(10),
            |_| None,
            &mut |paths| {
                assert!(!called);
                called = true;
                assert_eq!(paths.len(), 3);
                assert!(paths.iter().all(|path| path.amount_in == amount));
                // Even the cheapest outcome is negative. Clamping to zero
                // would choose the gross leader instead of the third pool.
                Ok(priced.then(|| {
                    paths
                        .iter()
                        .map(|path| {
                            let fee = if path.edges[0].pool_id == pools[2].pool_id {
                                11_000u64
                            } else {
                                13_000
                            };
                            Amount(fee.into())
                        })
                        .collect()
                }))
            },
        )
        .unwrap();
        assert_eq!(called, slots < 3 || limit.is_some_and(|n| n < 3));
        result
            .candidates
            .into_iter()
            .map(|p| p.edges[0].pool_id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(run(1, None, false), vec![pools[0].pool_id.clone()]);
    assert_eq!(run(1, None, true), vec![pools[2].pool_id.clone()]);
    assert_eq!(run(3, Some(1), true), vec![pools[2].pool_id.clone()]);
    let two = run(2, None, true);
    assert_eq!(
        two,
        vec![pools[2].pool_id.clone(), pools[0].pool_id.clone()]
    );
    assert_eq!(run(3, None, true).len(), 3);
}

fn limited_route_search(
    pools: &[Pool],
    routes: usize,
    slots: usize,
    parts: usize,
    cap: u64,
) -> (xone_routing::SearchResult, exact_out::ExactOutSearchResult) {
    limited_route_search_hops(pools, routes, slots, parts, cap, 2)
}

fn limited_route_search_hops(
    pools: &[Pool],
    routes: usize,
    slots: usize,
    parts: usize,
    cap: u64,
    max_hops: usize,
) -> (xone_routing::SearchResult, exact_out::ExactOutSearchResult) {
    let graph = Graph::build(pools).unwrap();
    let budget = Budget {
        max_candidates: slots,
        split_parts: parts,
        max_hops,
        max_expansions: 256,
    };
    let execution = || SearchExecution {
        max_pools_per_hop: None,
        control: None,
        funds: Some(FUNDS),
    };
    let cutoff = Instant::now() + Duration::from_secs(10);
    let amount = Amount(10_000u64.into());
    let forward = xone_routing::search_with_refinement_cutoff(
        &graph,
        pools,
        (SELL, BUY),
        &amount,
        budget,
        execution(),
        cutoff,
    )
    .unwrap();
    let reverse = exact_out::search_with_refinement_cutoff(
        &graph,
        pools,
        (SELL, BUY),
        (&amount, &Amount(cap.into())),
        budget,
        execution(),
        cutoff,
    )
    .unwrap();
    assert!(forward.budget_exhausted && reverse.budget_exhausted);
    assert!(!forward.search_work_limit_hit && !reverse.search_work_limit_hit);
    assert_eq!(forward.candidate_limit_dropped, routes - slots);
    assert_eq!(forward.candidates.len(), slots);
    assert_eq!(reverse.candidates.len(), slots);
    (forward, reverse)
}

#[test]
fn final_cut_preserves_v2_branches_even_when_the_whole_order_winner_is_direct() {
    let independent = "0x0000000000000000000000000000000000000004";
    let branch = "0x0000000000000000000000000000000000000005";
    for prefix in [true, false] {
        // Direct wins, followed by an independent route and two branches
        // with a common first or last pool. All pools have distinct pairs.
        let pools = [
            pool(10, SELL, BUY, 1_500_000),
            pool(11, SELL, independent, 1_100_000),
            pool(12, BUY, independent, 1_000_000),
            pool(13, SELL, MID, 1_000_000),
            pool(14, MID, BUY, 1_000_000),
            pool(15, if prefix { MID } else { SELL }, branch, 800_000),
            pool(16, if prefix { BUY } else { MID }, branch, 1_000_000),
        ];
        for parts in [1, 2] {
            let (forward, reverse) = limited_route_search_hops(&pools, 4, 3, parts, 20_000, 3);
            for paths in [
                forward.candidates.iter().map(|p| &p.edges).collect::<Vec<_>>(),
                reverse.candidates.iter().map(|p| &p.edges).collect::<Vec<_>>(),
            ] {
                assert!(paths.iter().any(|path| path[0].pool_id == pools[0].pool_id));
                let shared = &pools[if prefix { 3 } else { 4 }].pool_id;
                assert_eq!(
                    paths.iter().filter(|path| path.iter().any(|e| &e.pool_id == shared)).count(),
                    parts
                );
                assert_eq!(paths.iter().any(|path| path.len() == 3), parts == 2);
            }
        }
    }
}

#[test]
fn both_directions_retain_the_connected_intermediate_at_pool_and_final_caps() {
    let other = "0x0000000000000000000000000000000000000004";
    let extra = "0x0000000000000000000000000000000000000005";
    let pools = [
        pool(10, SELL, BUY, 1_100_000),
        pool(11, SELL, MID, 1_000_000),
        pool(12, MID, BUY, 1_000_000),
        pool(13, SELL, other, 950_000),
        pool_with_reserves(14, BUY, other, 950_000, 1_000_000),
        pool(15, other, extra, 1_000_000),
    ];
    for (forward, reverse) in [
        limited_route_search(&pools, 3, 2, 1, 20_000),
        capped_search(&pools, 2, 256, &[], 2),
    ] {
        for paths in [
            forward.candidates.iter().map(|p| &p.edges).collect::<Vec<_>>(),
            reverse.candidates.iter().map(|p| &p.edges).collect::<Vec<_>>(),
        ] {
            assert_eq!(paths.len(), 2);
            assert!(paths.iter().any(|path| path[0].pool_id == pools[0].pool_id));
            assert!(paths.iter().any(|path| path.len() == 2 && path[0].to == other));
        }
    }
}

#[test]
fn whole_direct_beats_shard_leader_without_losing_the_best_split() {
    let mut pools = vec![
        pool_with_reserves(10, SELL, BUY, 100_000, 103_000),
        pool(11, SELL, BUY, 1_000_000),
    ];
    pools[0].v2.as_mut().unwrap().factory = "0x00000000000000000000000000000000000000fb".into();
    for i in 0..2u8 {
        let middle = format!("0x{:040x}", 4 + i);
        pools.push(pool(12 + 2 * i, SELL, &middle, 1_000_000));
        pools.push(pool_with_reserves(
            13 + 2 * i,
            BUY,
            &middle,
            1_049_000 + u64::from(i) * 1000,
            1_000_000,
        ));
    }
    // Independent V2 integer amounts (received, required). Both direct
    // pools can fill the order but their ranking flips after the first part.
    let amounts = |a: u64, x: u64, y: u64| {
        (
            a * 997 * y / (1000 * x + 997 * a),
            x * a * 1000 / ((y - a) * 997) + 1,
        )
    };
    assert_eq!(amounts(2_500, 100_000, 103_000), (2_504, 2_496));
    assert_eq!(amounts(2_500, 1_000_000, 1_000_000), (2_486, 2_514));
    assert_eq!(amounts(10_000, 100_000, 103_000), (9_338, 10_786));
    assert_eq!(amounts(10_000, 1_000_000, 1_000_000), (9_871, 10_132));

    let (forward, reverse) = limited_route_search(&pools, 4, 3, 4, 11_000);
    assert_eq!(reverse.candidate_limit_dropped, 1);
    assert_eq!(forward.split_seed.len(), 2);
    assert!(forward
        .split_seed
        .iter()
        .all(|(index, _)| forward.candidates[*index].edges.len() == 2));
    assert_eq!(
        reverse
            .candidates
            .iter()
            .filter(|p| p.split_seed_output.is_some() && p.edges.len() == 2)
            .count(),
        2
    );
    assert!(forward.candidates.iter().any(|p| p.edges.len() == 1
        && p.edges[0].pool_id == pools[1].pool_id
        && p.amount_out == Amount(9_871u64.into())));
    assert!(reverse.candidates.iter().any(|p| p.edges.len() == 1
        && p.edges[0].pool_id == pools[1].pool_id
        && p.amount_in == Amount(10_132u64.into())));
}

#[test]
fn small_premium_pool_beats_every_deep_pair_split_before_candidate_truncation() {
    let mut pools = [
        pool(10, SELL, BUY, 1_000_000),
        pool_with_reserves(11, SELL, BUY, 11_000, 12_540),
        pool_with_reserves(12, SELL, BUY, 300_000, 300_000),
    ];
    pools[1].v2.as_mut().unwrap().factory = "0x00000000000000000000000000000000000000fb".into();
    pools[2].v2.as_mut().unwrap().factory = "0x00000000000000000000000000000000000000fc".into();
    let deep = pools[0].pool_id.clone();
    let premium = pools[1].pool_id.clone();
    // Independent V2 integer quotes, including the endpoints with one unused pool.
    let received = |a: u64, x: u64, y: u64| a * 997 * y / (1000 * x + 997 * a);
    let paid = |a: u64, x: u64, y: u64| {
        if a == 0 {
            0
        } else {
            x * a * 1000 / ((y - a) * 997) + 1
        }
    };
    let total = |quote: fn(u64, u64, u64) -> u64, part, x, y| {
        quote(10_000 - part, 1_000_000, 1_000_000) + quote(part, x, y)
    };
    let deep_pair = |quote: fn(u64, u64, u64) -> u64| {
        (0..=10_000).map(move |a| total(quote, a, 300_000, 300_000))
    };
    let best_out = deep_pair(received).max().unwrap();
    let best_in = deep_pair(paid).min().unwrap();
    assert_eq!((best_out, best_in), (9_894, 10_108));

    for _ in 0..pools.len() {
        let (forward, reverse) = limited_route_search(&pools, 3, 2, 20, 50_000);
        assert_eq!(reverse.candidate_limit_dropped, 1);
        assert!(forward.evaluations + forward.prefix_evaluations <= 256);
        assert!(reverse.evaluations <= 256);
        let inputs: BTreeMap<_, _> = forward
            .split_seed
            .iter()
            .map(|(i, a)| (&forward.candidates[*i].edges[0].pool_id, a))
            .collect();
        let outputs: BTreeMap<_, _> = reverse
            .candidates
            .iter()
            .map(|p| (&p.edges[0].pool_id, p.split_seed_output.as_ref().unwrap()))
            .collect();
        let premium_part = |seed: BTreeMap<&String, &Amount>| {
            assert_eq!(seed.len(), 2);
            assert_eq!(&seed[&deep].0 + &seed[&premium].0, 10_000u64.into());
            let part = u64::try_from(&seed[&premium].0).unwrap();
            assert!((1..2_500).contains(&part));
            part
        };
        assert!(total(received, premium_part(inputs), 11_000, 12_540) > best_out);
        assert!(total(paid, premium_part(outputs), 11_000, 12_540) < best_in);

        // The full-order fallback must still win when no pair fits the limit.
        let (single_in, single_out) = limited_route_search(&pools, 3, 1, 20, 50_000);
        assert_eq!(single_in.candidates[0].edges[0].pool_id, deep);
        assert_eq!(single_out.candidates[0].edges[0].pool_id, deep);
        assert!(single_in.split_seed.is_empty());
        assert!(single_out.candidates[0].split_seed_output.is_none());
        pools.rotate_left(1);
    }
}

#[test]
fn final_limit_keeps_fee_competitive_direct_and_gross_winner() {
    let (forward, reverse) = final_limit_search(2, 1, 11_000);
    assert_eq!(reverse.candidate_limit_dropped, 2);
    // Independent V2 integer arithmetic, including Router02's reverse +1.
    let swap = |input: u64, reserve: u64| input * 997 * reserve / (1_000_000_000 + input * 997);
    let required =
        |output: u64, reserve: u64| 1_000_000_000 * output / ((reserve - output) * 997) + 1;
    let direct_out = swap(10_000, 1_000_000);
    let direct_in = required(10_000, 1_000_000);
    let best_out = swap(swap(10_000, 1_000_000), 1_018_000);
    let best_in = required(required(10_000, 1_018_000), 1_000_000);
    let premium = 60;
    assert!(best_out > direct_out && best_out - premium < direct_out);
    assert!(best_in < direct_in && best_in + premium > direct_in);
    for (hops, output, input) in [(1, direct_out, direct_in), (2, best_out, best_in)] {
        assert!(forward.candidates.iter().any(|p| p.edges.len() == hops
            && p.amount_out == Amount(output.into())
            && p.amount_in == Amount(10_000u64.into())));
        assert!(reverse.candidates.iter().any(|p| p.edges.len() == hops
            && p.amount_in == Amount(input.into())
            && p.amount_out == Amount(10_000u64.into())));
    }
}

#[test]
fn final_limit_preserves_the_only_slot_and_respects_input_cap() {
    let (forward, reverse) = final_limit_search(1, 1, 11_000);
    assert_eq!(forward.candidates[0].amount_out, Amount(9_920u64.into()));
    assert_eq!(reverse.candidates[0].amount_in, Amount(10_082u64.into()));
    // One atom below the direct pool's full 10,132 requirement.
    let (_, capped) = final_limit_search(2, 1, 10_131);
    assert!(capped
        .candidates
        .iter()
        .all(|p| p.edges.len() == 2 && p.amount_in <= Amount(10_131u64.into())));
}

#[test]
fn final_limit_never_breaks_a_split_seed_to_make_room_for_direct() {
    for slots in [2, 3] {
        let (forward, reverse) = final_limit_search(slots, 2, 11_000);
        let mut inputs = Vec::new();
        for (index, amount) in &forward.split_seed {
            assert_eq!(forward.candidates[*index].edges.len(), 2);
            inputs.push(amount);
        }
        let outputs = reverse
            .candidates
            .iter()
            .filter_map(|p| {
                let amount = p.split_seed_output.as_ref()?;
                assert_eq!(p.edges.len(), 2);
                Some(amount)
            })
            .collect::<Vec<_>>();
        for amounts in [inputs, outputs] {
            assert_eq!(amounts.len(), 2);
            assert_eq!(
                amounts.iter().map(|n| &n.0).sum::<num_bigint::BigUint>(),
                10_000u64.into()
            );
        }
        assert_eq!(
            forward.candidates.iter().any(|p| p.edges.len() == 1),
            slots == 3
        );
        assert_eq!(
            reverse.candidates.iter().any(|p| p.edges.len() == 1),
            slots == 3
        );
    }
}

#[test]
fn candidate_cutoff_retains_only_a_full_size_fallback_under_the_request_constraints() {
    let pools = [pool(10, SELL, BUY, 110_000), pool(11, SELL, BUY, 1_000_000)];
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        split_parts: 4,
        max_hops: 1,
        max_candidates: 2,
        max_expansions: 32,
    };
    let cancelled = AtomicBool::new(false);
    let cutoff = Instant::now();
    let deadline = cutoff + Duration::from_secs(10);
    let execution = |deadline| SearchExecution {
        max_pools_per_hop: None,
        control: Some(SearchControl {
            cancel: &cancelled,
            deadline,
        }),
        funds: Some(FUNDS),
    };
    let amount: Amount = "100000".parse().unwrap();
    let max_input: Amount = "500000".parse().unwrap();
    let exact_in = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &amount,
        budget,
        execution(deadline),
        cutoff,
    )
    .unwrap();
    assert!(exact_in.refinement_deadline_hit && exact_in.budget_exhausted);
    assert_eq!(exact_in.candidates[0].amount_in, amount);

    let exact_out = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&amount, &max_input),
        budget,
        execution(deadline),
        cutoff,
    )
    .unwrap();
    assert!(exact_out.refinement_deadline_hit && exact_out.budget_exhausted);
    assert!(exact_out
        .candidates
        .iter()
        .any(|path| path.output_target() == &amount
            && path.amount_in <= max_input
            && path.edges[0].pool_id == pools[1].pool_id));

    let too_small: Amount = "100".parse().unwrap();
    let no_fallback = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&amount, &too_small),
        budget,
        execution(deadline),
        cutoff,
    )
    .unwrap();
    assert!(!no_fallback.refinement_deadline_hit);
    assert_eq!(no_fallback.expansions, 2);
    assert_eq!(
        exact_out::search_with_refinement_cutoff(
            &graph,
            &pools,
            (SELL, BUY),
            (&amount, &max_input),
            budget,
            execution(cutoff),
            cutoff,
        )
        .unwrap_err()
        .0,
        "BUDGET_EXHAUSTED"
    );
}

#[test]
fn exact_in_split_probes_preserve_the_best_full_order_prefix() {
    let mut pools = (10..14)
        .map(|id| pool_with_reserves(id, SELL, MID, 5_000, 5_000))
        .collect::<Vec<_>>();
    pools.push(pool(14, SELL, MID, 150_000));
    pools.push(pool(15, MID, BUY, 1_000_000));
    let graph = Graph::build(&pools).unwrap();
    let state = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect::<BTreeMap<_, _>>();
    let input = "100000".parse().unwrap();
    let suffix = graph.adjacency[MID]
        .iter()
        .find(|edge| edge.to == BUY)
        .unwrap();
    let (expected, path) = graph.adjacency[SELL]
        .iter()
        .map(|prefix| {
            let path = [prefix.clone(), suffix.clone()];
            let amount =
                xone_routing::evaluate_path_with_funds(&mut state.clone(), &path, &input, FUNDS)
                    .unwrap();
            (amount, path)
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .unwrap();
    assert_eq!(path[0].pool_id, pools[4].pool_id);

    let result = xone_routing::search_bounded_with_funds(
        &graph,
        &pools,
        SELL,
        BUY,
        &input,
        Budget {
            split_parts: 10,
            max_hops: 2,
            max_candidates: 2,
            max_expansions: 100,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(FUNDS),
        },
    )
    .unwrap();
    assert!(result.budget_exhausted);
    assert_eq!(result.dropped_labels, 1);
    assert!(result
        .candidates
        .iter()
        .any(|p| p.edges == path && p.amount_out == expected));
    assert!(result
        .candidates
        .iter()
        .any(|p| p.edges[0].pool_id != pools[4].pool_id));
}

#[test]
fn exact_out_split_probes_preserve_a_full_order_suffix() {
    let mut pools = vec![pool(10, SELL, MID, 1_000_000)];
    for id in 11..15 {
        pools.push(pool_with_reserves(id, MID, BUY, 5_000, 20_000));
    }
    pools.push(pool(15, MID, BUY, 1_000_000));
    let graph = Graph::build(&pools).unwrap();
    let state = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect::<BTreeMap<_, _>>();
    let output = "100000".parse().unwrap();
    let prefix = &graph.adjacency[SELL][0];
    let feasible = graph.adjacency[MID]
        .iter()
        .filter(|edge| edge.to == BUY)
        .filter_map(|suffix| {
            exact_out::evaluate_path(
                &mut state.clone(),
                &[prefix.clone(), suffix.clone()],
                &output,
                FUNDS,
            )
            .ok()
        })
        .collect::<Vec<_>>();
    let [expected] = feasible.as_slice() else {
        panic!("expected one full-order path")
    };

    let result = exact_out::search(
        &graph,
        &pools,
        SELL,
        BUY,
        &output,
        Budget {
            split_parts: 10,
            max_hops: 2,
            max_candidates: 2,
            max_expansions: 100,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(FUNDS),
        },
    )
    .unwrap();
    assert!(result.budget_exhausted);
    assert_eq!(result.dropped_labels, 1);
    assert!(result.candidates.iter().any(|p| p.edges == expected.edges
        && p.amount_in == expected.amount_in
        && p.output_target() == &output));
    assert!(result
        .candidates
        .iter()
        .any(|p| p.output_target() < &output));
}

#[test]
fn exact_out_beam_retains_parallel_suffixes_and_prioritizes_best_within_budget() {
    let mut pools = vec![pool(10, SELL, MID, 1_000_000)];
    for id in 11..=16 {
        pools.push(pool(id, MID, BUY, 1_000_000 + u64::from(id) * 50_000));
    }
    let graph = Graph::build(&pools).unwrap();
    let state: BTreeMap<_, _> = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let target = "1000".parse().unwrap();
    let prefix = &graph.adjacency[SELL][0];
    let mut oracle = graph.adjacency[MID]
        .iter()
        .filter(|edge| edge.to == BUY)
        .map(|suffix| {
            exact_out::evaluate_path(
                &mut state.clone(),
                &[prefix.clone(), suffix.clone()],
                &target,
                FUNDS,
            )
            .unwrap()
        })
        .collect::<Vec<_>>();
    oracle.sort_by(|a, b| a.amount_in.cmp(&b.amount_in));
    let search = |max_expansions, max_candidates| {
        exact_out::search(
            &graph,
            &pools,
            SELL,
            BUY,
            &target,
            Budget {
                split_parts: 1,
                max_hops: 2,
                max_candidates,
                max_expansions,
            },
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: Some(FUNDS),
            },
        )
        .unwrap()
    };
    let complete = search(100, 16);
    assert!(!complete.budget_exhausted);
    assert_eq!(complete.candidates.len(), oracle.len());
    assert_eq!(complete.evaluations, 2 * oracle.len());
    let truncated = search(14, 2);
    assert!(truncated.budget_exhausted);
    assert_eq!(truncated.max_labels_per_token, 4);
    assert_eq!(truncated.dropped_labels, 2);
    // Six suffixes and four retained labels can each take a final edge.
    assert_eq!(truncated.expansions, 10);
    assert_eq!(truncated.candidates.len(), 2);
    for (path, expected) in truncated.candidates.iter().zip(oracle) {
        assert_eq!(path.amount_in, expected.amount_in);
        assert_eq!(path.amount_out, target);
        assert_eq!(path.edges, expected.edges);
    }
}

#[test]
fn exact_in_beam_prioritizes_the_best_full_order_prefix_after_parallel_pool_pruning() {
    let mut pools = Vec::new();
    for id in 10..=15 {
        pools.push(pool(id, SELL, MID, 1_000_000 + u64::from(id) * 50_000));
    }
    pools.push(pool(16, MID, BUY, 1_000_000));
    let graph = Graph::build(&pools).unwrap();
    let state: BTreeMap<_, _> = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let input = "1000".parse().unwrap();
    let suffix = graph.adjacency[MID]
        .iter()
        .find(|edge| edge.to == BUY)
        .unwrap();
    let mut oracle = graph.adjacency[SELL]
        .iter()
        .map(|prefix| {
            let path = [prefix.clone(), suffix.clone()];
            let output =
                xone_routing::evaluate_path_with_funds(&mut state.clone(), &path, &input, FUNDS)
                    .unwrap();
            (output, path)
        })
        .collect::<Vec<_>>();
    oracle.sort_by(|a, b| b.0.cmp(&a.0));
    let result = xone_routing::search_bounded_with_funds(
        &graph,
        &pools,
        SELL,
        BUY,
        &input,
        Budget {
            split_parts: 1,
            max_hops: 2,
            max_candidates: 2,
            max_expansions: 20,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(FUNDS),
        },
    )
    .unwrap();
    assert!(result.budget_exhausted);
    assert_eq!(result.max_labels_per_token, 4);
    assert_eq!(result.dropped_labels, 2);
    assert_eq!(result.prefix_evaluations, 6);
    // Six prefixes and four retained labels can each take a final edge.
    assert_eq!(result.expansions, 10);
    assert_eq!(result.candidates.len(), 2);
    for (path, (output, edges)) in result.candidates.iter().zip(oracle) {
        assert_eq!(path.edges, edges);
        assert_eq!(path.amount_in, input);
        assert_eq!(path.amount_out, output);
    }
}

#[test]
fn per_hop_limit_keeps_the_better_direct_pool_in_both_directions() {
    let pools = [
        pool(10, SELL, MID, 1_000_000),
        pool(11, MID, BUY, 1_000_000),
        pool(12, SELL, BUY, 1_000_000),
        pool(13, SELL, BUY, 1_500_000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        split_parts: 1,
        max_hops: 2,
        max_candidates: 8,
        max_expansions: 32,
    };
    let execution = || SearchExecution {
        max_pools_per_hop: Some(1),
        control: None,
        funds: Some(FUNDS),
    };
    let amount: Amount = "1000".parse().unwrap();
    let max_input: Amount = "2000".parse().unwrap();
    let exact_in = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &amount,
        budget,
        execution(),
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(exact_in.pool_limit_hit && exact_in.budget_exhausted);
    assert_eq!(exact_in.candidates.len(), 1);
    assert_eq!(exact_in.candidates[0].edges[0].pool_id, pools[3].pool_id);

    let exact_out = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&amount, &max_input),
        budget,
        execution(),
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(exact_out.pool_limit_hit && exact_out.budget_exhausted);
    assert_eq!(exact_out.candidates.len(), 1);
    assert_eq!(exact_out.candidates[0].edges[0].pool_id, pools[3].pool_id);
}

#[test]
fn per_hop_limit_leaves_a_continuation_when_direct_pools_only_fill_shards() {
    let pools = [
        pool(10, SELL, BUY, 750),
        pool(11, SELL, MID, 1_000_000),
        pool(12, MID, BUY, 1_000_000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let output = "1000".parse().unwrap();
    let max_input = "3000000".parse().unwrap();
    let search = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&output, &max_input),
        Budget {
            split_parts: 2,
            max_hops: 2,
            max_candidates: 8,
            max_expansions: 32,
        },
        SearchExecution {
            max_pools_per_hop: Some(1),
            control: None,
            funds: Some(FUNDS),
        },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(search.pool_limit_hit && search.budget_exhausted);
    assert_eq!(search.candidates.len(), 1);
    assert_eq!(search.candidates[0].tokens, [SELL, MID, BUY]);
    assert_eq!(search.candidates[0].output_target(), &output);
}

#[test]
fn per_hop_limit_preserves_the_only_fillable_exact_out_shard_pair() {
    // Together the two best-rate pools hold only 800 units of BUY. Even
    // the two-hop route cannot fill 1,000 on its own.
    let mut pools = [
        pool_with_reserves(10, SELL, BUY, 100, 400),
        pool_with_reserves(11, SELL, BUY, 100, 400),
        pool(12, SELL, MID, 1_000_000),
        pool_with_reserves(13, MID, BUY, 10_000, 900),
    ];
    pools[1].v2.as_mut().unwrap().factory = "0x00000000000000000000000000000000000000fb".into();
    let output = Amount(1_000u64.into());
    let max_input = Amount(3_000_000u64.into());
    let search = exact_out::search_with_refinement_cutoff(
        &Graph::build(&pools).unwrap(),
        &pools,
        (SELL, BUY),
        (&output, &max_input),
        Budget {
            split_parts: 4,
            max_hops: 2,
            max_candidates: 8,
            max_expansions: 256,
        },
        SearchExecution {
            max_pools_per_hop: Some(2),
            control: None,
            funds: Some(FUNDS),
        },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(search.pool_limit_hit && search.budget_exhausted);
    assert_eq!(search.candidates.len(), 2);
    let mut state = pools.into_iter().map(|p| (p.pool_id.clone(), p)).collect();
    let mut sold = Amount::zero();
    let mut bought = Amount::zero();
    for (hops, target, required) in [(1, 250u64, 168u64), (2, 750, 52_958)] {
        let path = search
            .candidates
            .iter()
            .find(|p| p.edges.len() == hops)
            .unwrap();
        let target = Amount(target.into());
        let quote = exact_out::evaluate_path(&mut state, &path.edges, &target, FUNDS).unwrap();
        assert_eq!(quote.amount_out, target);
        assert_eq!(quote.amount_in, Amount(required.into()));
        sold.0 += quote.amount_in.0;
        bought.0 += quote.amount_out.0;
    }
    assert_eq!(bought, output);
    assert!(sold <= max_input);
}

#[test]
fn per_hop_limit_keeps_the_measured_best_continuation_in_both_directions() {
    const NEXT: &str = "0x0000000000000000000000000000000000000005";
    const REVERSE_DEAD_END: &str = "0x0000000000000000000000000000000000000004";
    let pools = [
        pool(8, SELL, MID, 2_000_000),
        pool_with_reserves(9, BUY, REVERSE_DEAD_END, 2_000_000, 1_000_000),
        pool(10, SELL, NEXT, 800_000),
        pool(11, SELL, NEXT, 1_250_000),
        pool_with_reserves(12, BUY, NEXT, 750_000, 1_000_000),
        pool_with_reserves(13, BUY, NEXT, 1_200_000, 1_000_000),
    ];
    for max_hops in 2..=4 {
        let mut reordered = pools.clone();
        for _ in 0..pools.len() {
            let (input, output) = limited_continuation(&reordered, max_hops, 32, &[], &[11, 13]);
            assert!(input.pool_limit_hit && output.pool_limit_hit);
            assert!(input.budget_exhausted && output.budget_exhausted);
            reordered.rotate_left(1);
        }
    }
}

fn capped_search(
    pools: &[Pool],
    max_hops: usize,
    max_expansions: usize,
    excluded: &[Pool],
    limit: usize,
) -> (xone_routing::SearchResult, exact_out::ExactOutSearchResult) {
    let graph = Graph::build(pools).unwrap();
    let exclude = |pool: &Pool| {
        excluded
            .iter()
            .any(|p| p.pool_id == pool.pool_id)
            .then_some("TEST_EXCLUDED")
    };
    let budget = Budget {
        split_parts: 1,
        max_hops,
        max_candidates: 8,
        max_expansions,
    };
    let execution = || SearchExecution {
        max_pools_per_hop: Some(limit),
        control: None,
        funds: Some(FUNDS),
    };
    let amount: Amount = "1000".parse().unwrap();
    let max_input: Amount = "3000".parse().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let input = xone_routing::search_with_refinement_cutoff_and_exclusions(
        &graph,
        pools,
        (SELL, BUY),
        &amount,
        budget,
        execution(),
        deadline,
        exclude,
    )
    .unwrap();
    let output = exact_out::search_with_refinement_cutoff_and_exclusions(
        &graph,
        pools,
        (SELL, BUY),
        (&amount, &max_input),
        budget,
        execution(),
        deadline,
        exclude,
    )
    .unwrap();
    assert!(input.expansions <= max_expansions && output.expansions <= max_expansions);
    (input, output)
}

fn limited_continuation(
    pools: &[Pool],
    max_hops: usize,
    max_expansions: usize,
    excluded: &[Pool],
    expected_ids: &[u8],
) -> (xone_routing::SearchResult, exact_out::ExactOutSearchResult) {
    let (input, output) = capped_search(pools, max_hops, max_expansions, excluded, 1);
    let amount = Amount(1000u64.into());
    assert_eq!(input.candidates.len(), 1);
    assert_eq!(output.candidates.len(), 1);
    for edges in [&input.candidates[0].edges, &output.candidates[0].edges] {
        assert_eq!(edges.len(), expected_ids.len());
        for (edge, id) in edges.iter().zip(expected_ids) {
            assert_eq!(edge.pool_id, format!("0x{id:040x}"));
        }
    }
    assert_eq!(input.candidates[0].amount_in, amount);
    assert_eq!(output.candidates[0].output_target(), &amount);
    (input, output)
}

#[test]
fn full_direct_pools_compete_with_completed_continuations_at_the_same_hop() {
    const INNER: &str = "0x0000000000000000000000000000000000000004";
    // At the root, after a common prefix (forward), and before a common
    // suffix (reverse), the two direct pools can fill every slot.
    for (from, via, to, hops) in [
        (SELL, MID, BUY, 2),
        (MID, INNER, BUY, 3),
        (SELL, MID, INNER, 3),
    ] {
        for (limit, last_reserve, blocked, keep_via) in [
            (2, 1_100_000, false, true),
            (1, 1_100_000, false, false),
            (2, 1_100_000, true, false),
            (2, 700_000, false, false),
        ] {
            let mut pools = vec![
                pool(10, from, to, 1_000_000),
                pool(11, from, to, 900_000),
                pool(12, from, via, 1_100_000),
                if via < to {
                    pool(13, via, to, last_reserve)
                } else {
                    pool_with_reserves(13, to, via, last_reserve, 1_000_000)
                },
            ];
            let excluded = if blocked {
                vec![pools[3].clone()]
            } else {
                vec![]
            };
            let mut expected = vec![vec![10]];
            if limit == 2 {
                expected.push(if keep_via { vec![12, 13] } else { vec![11] });
            }
            if from != SELL {
                pools.push(pool(14, SELL, from, 1_000_000));
                for path in &mut expected {
                    path.insert(0, 14);
                }
            }
            if to != BUY {
                pools.push(pool(15, BUY, to, 1_000_000));
                for path in &mut expected {
                    path.push(15);
                }
            }
            for _ in 0..pools.len() {
                let (forward, reverse) = capped_search(&pools, hops, 64, &excluded, limit);
                // Only the direction facing a terminal pair has a direct fallback.
                if to == BUY {
                    assert_eq!(forward.candidates.len(), limit);
                    if keep_via {
                        assert!(forward.pool_limit_hit && forward.budget_exhausted);
                    }
                }
                if from == SELL {
                    assert_eq!(reverse.candidates.len(), limit);
                    if keep_via {
                        assert!(reverse.pool_limit_hit && reverse.budget_exhausted);
                    }
                }
                for path in &expected {
                    let ids: Vec<_> = path.iter().map(|id| format!("0x{id:040x}")).collect();
                    let matches =
                        |edges: &[xone_routing::Edge]| edges.iter().map(|e| &e.pool_id).eq(&ids);
                    // Independent integer V2 amounts in execution and reverse order.
                    let reserves = path.iter().map(|id| match id {
                        11 => 900_000,
                        12 => 1_100_000,
                        13 => last_reserve,
                        _ => 1_000_000,
                    });
                    let out = reserves
                        .clone()
                        .fold(1000u64, |a, y| a * 997 * y / (1_000_000_000 + a * 997));
                    let required = reserves
                        .rev()
                        .fold(1000u64, |a, y| 1_000_000_000 * a / ((y - a) * 997) + 1);
                    if to == BUY {
                        assert!(forward.candidates.iter().any(|p| matches(&p.edges)
                            && p.amount_in == Amount(1000u64.into())
                            && p.amount_out == Amount(out.into())));
                    }
                    if from == SELL {
                        assert!(reverse.candidates.iter().any(|p| matches(&p.edges)
                            && p.output_target() == &Amount(1000u64.into())
                            && p.amount_in == Amount(required.into())));
                    }
                }
                pools.rotate_left(1);
            }
        }
    }
}

#[test]
fn per_hop_limit_skips_an_excluded_bridge_but_preserves_longer_paths() {
    const END: &str = "0x0000000000000000000000000000000000000004";
    const LEFT: &str = "0x0000000000000000000000000000000000000005";
    const RIGHT: &str = "0x0000000000000000000000000000000000000006";
    const MIDDLE: &str = "0x0000000000000000000000000000000000000007";
    let mut pools = vec![
        pool(8, SELL, MID, 1_000_000),
        pool(9, MID, END, 1_000_000),
        pool(10, BUY, END, 1_000_000),
        pool(11, SELL, LEFT, 1_000_000),
        pool(12, LEFT, RIGHT, 1_000_000),
        pool(13, BUY, RIGHT, 1_000_000),
    ];
    for hops in [3, 4] {
        let (input, output) = limited_continuation(&pools, hops, 32, &pools[1..2], &[11, 12, 13]);
        for excluded in [&input.excluded_pools, &output.excluded_pools] {
            assert_eq!(excluded[&pools[1].pool_id], "TEST_EXCLUDED");
        }
    }
    pools[4] = pool(12, LEFT, MIDDLE, 1_000_000);
    pools.push(pool(14, RIGHT, MIDDLE, 1_000_000));
    limited_continuation(&pools, 4, 32, &pools[1..2], &[11, 12, 14, 13]);
}

#[test]
fn per_hop_limit_keeps_unknown_branches_after_bounded_lookahead() {
    const NEXT: &str = "0x0000000000000000000000000000000000000005";
    let mut pools = vec![
        pool(8, SELL, MID, 1_000_000),
        pool(9, MID, NEXT, 1_000_000),
        pool(10, BUY, NEXT, 1_000_000),
    ];
    // Both directions exhaust lookahead on excluded shortcut pools. The
    // ordinary beam can still discover the sole valid three-hop path.
    for id in 11..21 {
        pools.push(pool(id, MID, BUY, 1_000_000));
        pools.push(pool(id + 10, SELL, NEXT, 1_000_000));
    }
    let (input, output) = limited_continuation(&pools, 3, 6, &pools[3..], &[8, 9, 10]);
    assert!(!input.pool_limit_hit && !output.pool_limit_hit);
}

#[test]
fn per_hop_limit_keeps_a_small_pool_and_the_full_order_fallback() {
    let pools = [
        pool(10, SELL, BUY, 1_000_000),
        pool(11, SELL, BUY, 800_000),
        pool_with_reserves(12, SELL, BUY, 12_000, 40_000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        split_parts: 4,
        max_hops: 1,
        max_candidates: 8,
        max_expansions: 32,
    };
    let execution = || SearchExecution {
        max_pools_per_hop: Some(2),
        control: None,
        funds: Some(FUNDS),
    };
    let amount: Amount = "100000".parse().unwrap();
    let max_input: Amount = "250000".parse().unwrap();
    let cutoff = Instant::now() + Duration::from_secs(10);
    let exact_in = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &amount,
        budget,
        execution(),
        cutoff,
    )
    .unwrap();
    let exact_out = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&amount, &max_input),
        budget,
        execution(),
        cutoff,
    )
    .unwrap();
    let mut expected = [pools[0].pool_id.as_str(), pools[2].pool_id.as_str()];
    expected.sort_unstable();
    for mut selected in [
        exact_in
            .candidates
            .iter()
            .map(|path| path.edges[0].pool_id.as_str())
            .collect::<Vec<_>>(),
        exact_out
            .candidates
            .iter()
            .map(|path| path.edges[0].pool_id.as_str())
            .collect::<Vec<_>>(),
    ] {
        selected.sort_unstable();
        assert_eq!(selected, expected);
    }
}
