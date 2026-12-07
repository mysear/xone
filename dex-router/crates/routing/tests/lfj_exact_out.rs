use serde_json::Value;
use std::collections::BTreeMap;
use xone_domain::{Amount, Pool};
use xone_routing::{Budget, Edge, Funds, Graph, SearchExecution};
fn data() -> Value {
    serde_json::from_str(include_str!("../../../test/contracts/lfj-exact-out.json")).unwrap()
}
fn edge(p: &Pool, zero: bool) -> Edge {
    Edge {
        orca_two_hop: false,
        pool_id: p.pool_id.clone(),
        protocol: p.protocol.clone(),
        zero_for_one: zero,
        to: if zero {
            p.token1.clone()
        } else {
            p.token0.clone()
        },
        from_token: None,
    }
}

#[test]
fn lfj_graph_updates_directions_as_output_liquidity_appears_and_disappears() {
    let fixture = data();
    let mut pool: Pool = serde_json::from_value(fixture["cases"][0]["pool"].clone()).unwrap();
    let state = pool.lfj.as_mut().unwrap();
    let active = xone_domain::lfj::field(&state.parameters, 232, 24) as u32;
    assert!(active > 1 && active < 0xfffffe);
    state.bins.clear();
    state.raw_reserve0 = state.protocol_fees0.clone();
    state.raw_reserve1 = state.protocol_fees1.clone();
    let empty = Graph::build(std::slice::from_ref(&pool)).unwrap();
    assert!(empty.adjacency.is_empty());
    assert_eq!(
        empty.excluded_pools[&pool.pool_id],
        "LFJ_NO_REACHABLE_LIQUIDITY"
    );

    let mut funded = pool.clone();
    let state = funded.lfj.as_mut().unwrap();
    state.raw_reserve1.0 += 100u8;
    state.bins.push(xone_domain::lfj::LfjBin {
        id: active - 1,
        reserve0: Amount::zero(),
        reserve1: "100".parse().unwrap(),
        total_shares: "100".parse().unwrap(),
    });
    state.max_steps = 1;
    assert!(empty
        .update(std::slice::from_ref(&funded))
        .unwrap()
        .is_none());

    let state = funded.lfj.as_mut().unwrap();
    state.max_steps = 2;
    let one_way = empty
        .update(std::slice::from_ref(&funded))
        .unwrap()
        .unwrap();
    assert_eq!(
        one_way.adjacency[&pool.token0].as_slice(),
        [edge(&pool, true)]
    );
    assert!(!one_way.adjacency.contains_key(&pool.token1));
    assert!(one_way.excluded_pools.is_empty());

    let state = funded.lfj.as_mut().unwrap();
    state.raw_reserve0.0 += 100u8;
    state.bins.push(xone_domain::lfj::LfjBin {
        id: active + 1,
        reserve0: "100".parse().unwrap(),
        reserve1: Amount::zero(),
        total_shares: "100".parse().unwrap(),
    });
    let both = one_way
        .update(std::slice::from_ref(&funded))
        .unwrap()
        .unwrap();
    assert_eq!(
        both.adjacency[&pool.token1].as_slice(),
        [edge(&pool, false)]
    );
    let revoked = both.update(std::slice::from_ref(&pool)).unwrap().unwrap();
    assert_eq!(revoked.adjacency, empty.adjacency);
    assert_eq!(revoked.excluded_pools, empty.excluded_pools);
}

#[test]
fn lfj_capacity_recovers_shards_smaller_than_the_grid_in_both_quote_modes() {
    use xone_domain::lfj::{set_field, LfjBin};
    use xone_protocol_math::{exact_out::quote_exact_out, quote_exact_in};

    let fixture = data();
    let mut pool: Pool = serde_json::from_value(fixture["cases"][0]["pool"].clone()).unwrap();
    pool.chain_key = "evm:43114".into();
    let active = 1u32 << 23;
    let capacity: Amount = "75".parse().unwrap();
    let order: Amount = "200".parse().unwrap();
    let half: Amount = "100".parse().unwrap();
    let neighbor_reserve: Amount = "200".parse().unwrap();
    let budget = Budget {
        max_hops: 1,
        max_candidates: 4,
        max_expansions: 24,
        split_parts: 2,
    };

    for (next_bins, expected_error) in [(false, "LFJ_OUT_OF_LIQUIDITY"), (true, "LFJ_MAX_STEPS")] {
        let state = pool.lfj.as_mut().unwrap();
        state.parameters = Amount::zero();
        set_field(&mut state.parameters, 232, 24, u64::from(active));
        state.oracle_samples.clear();
        state.protocol_fees0 = Amount::zero();
        state.protocol_fees1 = Amount::zero();
        state.max_steps = 1;
        state.bins = vec![LfjBin {
            id: active,
            reserve0: capacity.clone(),
            reserve1: capacity.clone(),
            total_shares: capacity.clone(),
        }];
        state.raw_reserve0 = capacity.clone();
        state.raw_reserve1 = capacity.clone();
        if next_bins {
            state.bins.insert(
                0,
                LfjBin {
                    id: active - 1,
                    reserve0: Amount::zero(),
                    reserve1: neighbor_reserve.clone(),
                    total_shares: neighbor_reserve.clone(),
                },
            );
            state.bins.push(LfjBin {
                id: active + 1,
                reserve0: neighbor_reserve.clone(),
                reserve1: Amount::zero(),
                total_shares: neighbor_reserve.clone(),
            });
            state.raw_reserve0.0 += &neighbor_reserve.0;
            state.raw_reserve1.0 += &neighbor_reserve.0;
        }

        let pools = std::slice::from_ref(&pool);
        let graph = Graph::build(pools).unwrap();
        for (zero, sell, buy) in [
            (true, &pool.token0, &pool.token1),
            (false, &pool.token1, &pool.token0),
        ] {
            for amount in [&order, &half] {
                assert_eq!(
                    quote_exact_in(&pool, amount, zero).unwrap_err().0,
                    expected_error
                );
                assert_eq!(
                    quote_exact_out(&pool, amount, zero).unwrap_err().0,
                    expected_error
                );
            }

            let exact_in = xone_routing::search(&graph, pools, sell, buy, &order, budget).unwrap();
            let shard = &exact_in.candidates[0];
            let settled = quote_exact_in(&pool, &shard.amount_in, zero).unwrap();
            assert_eq!(shard.amount_in, capacity);
            assert_eq!(shard.amount_out, settled.amount_out);
            assert_eq!(settled.remaining_in, Amount::zero());

            let exact_out = xone_routing::exact_out::search(
                &graph,
                pools,
                sell,
                buy,
                &order,
                budget,
                SearchExecution {
                    max_pools_per_hop: None,
                    control: None,
                    funds: None,
                },
            )
            .unwrap();
            let shard = &exact_out.candidates[0];
            let settled = quote_exact_out(&pool, shard.output_target(), zero).unwrap();
            assert_eq!(shard.output_target(), &capacity);
            assert_eq!(shard.amount_in, settled.amount_in);
            assert_eq!(shard.amount_out, settled.amount_out);
        }
    }
}

#[test]
fn avalanche_lfj_and_v3_estimates_account_for_surplus_in_both_directions() {
    let f = data();
    let sample = f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["original"]["active_offset"] == 500 && c["zero_for_one"] == true)
        .unwrap();
    let mut lfj: Pool = serde_json::from_value(sample["pool"].clone()).unwrap();
    let mut v3: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    lfj.chain_key = "evm:43114".into();
    v3.chain_key = lfj.chain_key.clone();
    v3.token1 = lfj.token1.clone();
    let pools = vec![lfj.clone(), v3.clone()];
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        max_hops: 2,
        max_candidates: 8,
        max_expansions: 100,
        split_parts: 1,
    };
    let funds = Funds {
        sender: f["deployment"]["sender"].as_str().unwrap(),
        recipient: f["deployment"]["recipient"].as_str().unwrap(),
    };
    for (first, second, target) in [(&lfj, &v3, "5"), (&v3, &lfj, "7")] {
        let first_edge = edge(first, true);
        let second_edge = edge(second, false);
        let target: Amount = target.parse().unwrap();
        let downstream =
            xone_protocol_math::exact_out::quote_exact_out(second, &target, false).unwrap();
        let upstream =
            xone_protocol_math::exact_out::quote_exact_out(first, &downstream.amount_in, true)
                .unwrap();
        let result = xone_routing::exact_out::search(
            &graph,
            &pools,
            &first.token0,
            &second.token0,
            &target,
            budget,
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
        )
        .unwrap();
        assert_eq!(result.candidates.len(), 1);
        let route = &result.candidates[0];
        assert_eq!(route.amount_in, upstream.amount_in);
        assert_eq!(route.amounts[1], downstream.amount_in);
        assert_eq!(route.amount_out, downstream.amount_out);
        assert_eq!(route.output_target(), &target);
        if first.lfj.is_some() {
            assert!(upstream.amount_out > downstream.amount_in);
            assert_eq!(
                route.intermediate_surplus[&first.token1],
                Amount(&upstream.amount_out.0 - &downstream.amount_in.0)
            );
        } else {
            assert!(route.intermediate_surplus.is_empty());
        }
        let initial = BTreeMap::from([
            (lfj.pool_id.clone(), lfj.clone()),
            (v3.pool_id.clone(), v3.clone()),
        ]);
        let mut state = initial.clone();
        let edges = [first_edge, second_edge];
        assert!(
            xone_routing::exact_out::evaluate_path(&mut state, &edges, &target, funds).is_err()
        );
        assert_eq!(state, initial);
        xone_routing::exact_out::evaluate_path_context(&mut state, &edges, &target, None).unwrap();
        assert_eq!(state[&first.pool_id], upstream.next_pool);
        assert_eq!(state[&second.pool_id], downstream.next_pool);
    }
}

#[test]
fn lfj_routes_separate_target_actual_and_surplus_without_clamping_state() {
    let f = data();
    let funds = Funds {
        sender: f["deployment"]["sender"].as_str().unwrap(),
        recipient: f["deployment"]["recipient"].as_str().unwrap(),
    };
    let mut extra = 0;
    for c in f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["full_target"] == true)
    {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let target: Amount = c["target_output"].as_str().unwrap().parse().unwrap();
        let e = edge(&p, c["zero_for_one"].as_bool().unwrap());
        let mut state = BTreeMap::from([(p.pool_id.clone(), p)]);
        let q = xone_routing::exact_out::evaluate_path(&mut state, &[e], &target, funds).unwrap();
        assert_eq!(q.output_target(), &target);
        assert_eq!(
            q.amount_out.to_string(),
            c["actual_output"].as_str().unwrap()
        );
        assert_eq!(q.amounts.last(), Some(&q.amount_out));
        assert_eq!(
            serde_json::to_value(state.values().next().unwrap()).unwrap(),
            c["actual_pool"]
        );
        if c["output_surplus"] != "0" {
            assert_eq!(q.target_output, Some(target));
            extra += 1;
        } else {
            assert!(q.target_output.is_none());
            assert!(serde_json::to_value(q)
                .unwrap()
                .get("target_output")
                .is_none());
        }
    }
    assert_eq!(extra, 60);
}
#[test]
fn lfj_target_search_keeps_funded_minimums_and_rejects_internal_or_repeated_paths() {
    let f = data();
    let p: Pool = serde_json::from_value(
        f["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["original"]["active_offset"] == 500 && c["zero_for_one"] == true)
            .unwrap()["pool"]
            .clone(),
    )
    .unwrap();
    let pools = vec![p.clone()];
    let graph = Graph::build(&pools).unwrap();
    let target: Amount = "7".parse().unwrap();
    let funds = Funds {
        sender: f["deployment"]["sender"].as_str().unwrap(),
        recipient: f["deployment"]["recipient"].as_str().unwrap(),
    };
    let q = xone_routing::exact_out::search(
        &graph,
        &pools,
        &p.token0,
        &p.token1,
        &target,
        Budget {
            max_hops: 3,
            max_candidates: 8,
            max_expansions: 100,
            split_parts: 4,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(funds),
        },
    )
    .unwrap();
    assert_eq!(q.candidates.len(), 1);
    assert_eq!(q.candidates[0].output_target(), &target);
    assert_eq!(q.candidates[0].amount_out.to_string(), "8");
    let base = BTreeMap::from([(p.pool_id.clone(), p.clone())]);
    for recipient in [
        &p.pool_id,
        &p.lfj.as_ref().unwrap().factory,
        &p.lfj.as_ref().unwrap().implementation,
    ] {
        let mut state = base.clone();
        assert!(xone_routing::exact_out::evaluate_path(
            &mut state,
            &[edge(&p, true)],
            &target,
            Funds {
                sender: funds.sender,
                recipient
            }
        )
        .is_err());
        assert_eq!(state, base);
    }
    let mut state = base.clone();
    assert!(xone_routing::exact_out::evaluate_path(
        &mut state,
        &[edge(&p, true), edge(&p, false)],
        &target,
        funds
    )
    .is_err());
    assert_eq!(state, base);
}
