use std::{
    collections::BTreeMap,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use xone_domain::{Amount, Pool};
use xone_routing::{Budget, Edge, Funds, Graph, SearchControl, SearchExecution};
fn data() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../test/contracts/v2-exact-out.json")).unwrap()
}
fn edges(pools: &[Pool], tokens: &[serde_json::Value]) -> Vec<Edge> {
    tokens
        .windows(2)
        .map(|p| {
            let from = p[0].as_str().unwrap();
            let to = p[1].as_str().unwrap();
            let pool = pools
                .iter()
                .find(|p| {
                    (p.token0 == from && p.token1 == to) || (p.token1 == from && p.token0 == to)
                })
                .unwrap();
            Edge {
                orca_two_hop: false,
                pool_id: pool.pool_id.clone(),
                protocol: pool.protocol.clone(),
                zero_for_one: pool.token0 == from,
                to: to.into(),
                from_token: None,
            }
        })
        .collect()
}

#[test]
fn funded_volatile_paths_accept_eight_hops_and_reject_nine_atomically() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let mut raw = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["pool"]["protocol"] == "aerodrome-v2-volatile")
        .unwrap()["pool"]
        .clone();
    raw["chain_key"] = "evm:8453".into();
    raw["stable"]["factory"] = "0x420dd381b31aef6683db6b902084cb0ffece40da".into();
    raw["stable"]["implementation"] = "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7".into();
    raw["stable"]["implementation_code_sha256"] = "c".repeat(64).into();
    raw["stable"]["raw_balance0"] = raw["reserve0"].clone();
    raw["stable"]["raw_balance1"] = raw["reserve1"].clone();
    check_funded_pair_hop_limit(serde_json::from_value(raw).unwrap());
}

#[test]
fn funded_pancake_paths_require_one_bank_and_accept_at_most_eight_hops() {
    use xone_domain::v2_swap::{V2SwapState, PANCAKE_FACTORY_CODE_SHA256};
    let mut pool = pancake_pair(&data());
    pool.reserve0 = "1000000".parse().unwrap();
    pool.reserve1 = "2000000".parse().unwrap();
    pool.v2.as_mut().unwrap().swap = Some(V2SwapState {
        raw_balance0: pool.reserve0.clone(),
        raw_balance1: pool.reserve1.clone(),
        block_timestamp_last: 100,
        price0_cumulative_last: Amount::zero(),
        price1_cumulative_last: Amount::zero(),
        unlocked: true,
        factory_code_sha256: PANCAKE_FACTORY_CODE_SHA256.into(),
        bank_block_number: 10,
        bank_block_hash: format!("0x{}", "ab".repeat(32)),
        bank_unix_timestamp: 103,
    });
    check_funded_pair_hop_limit(pool);
}

fn check_funded_pair_hop_limit(template: Pool) {
    // Alternating token order exercises both swap directions within each path.
    let tokens =
        [1, 10, 2, 9, 3, 8, 4, 7, 5, 6].map(|id| serde_json::json!(format!("0x{id:040x}")));
    let mut pools = Vec::new();
    for (index, pair) in tokens.windows(2).enumerate() {
        let mut pool = template.clone();
        pool.pool_id = format!("0x{:040x}", 100 + index);
        let a = pair[0].as_str().unwrap();
        let b = pair[1].as_str().unwrap();
        pool.token0 = a.min(b).into();
        pool.token1 = a.max(b).into();
        pools.push(pool);
    }
    check_pair_path_replay(&pools, &tokens, false);
    // Replace two interior hops so either endpoint can still be a Pair.
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-exact-out.json")).unwrap();
    let mut concentrated: Pool = serde_json::from_value(fixture["cases"][0]["pool"].clone()).unwrap();
    concentrated.chain_key = template.chain_key.clone();
    let v3 = concentrated.v3.as_mut().unwrap();
    if template.has_pancake_v2_swap() {
        v3.factory = xone_domain::v3::PANCAKE_V3_BSC_FACTORY.into();
        v3.factory_code_sha256 = xone_domain::v3::PANCAKE_V3_BSC_FACTORY_SHA256.into();
    } else {
        v3.factory = "0x33128a8fc17869897dce68ed026d694621f6fdfd".into();
        v3.factory_code_sha256 =
            "8545609892cc8d7d608dd4420ee110ab98448730570824fb029228e33846d28c".into();
    }
    if template.has_pancake_v2_swap() {
        concentrated.protocol = "pancake-v3".into();
        concentrated.adapter_version = "pancake-v3/core-1".into();
    }
    for index in [2, 5] {
        concentrated.pool_id = pools[index].pool_id.clone();
        concentrated.token0 = pools[index].token0.clone();
        concentrated.token1 = pools[index].token1.clone();
        pools[index] = concentrated.clone();
    }
    check_pair_path_replay(&pools, &tokens, true);
}

fn check_pair_path_replay(pools: &[Pool], tokens: &[serde_json::Value], mixed_v3: bool) {
    let template = &pools[0];
    let path = edges(pools, tokens);
    let state: BTreeMap<_, _> = pools.iter().map(|p| (p.pool_id.clone(), p.clone())).collect();
    let funds = Funds {
        sender: "0x0000000000000000000000000000000000000051",
        recipient: "0x0000000000000000000000000000000000000052",
    };
    let output: Amount = "10000".parse().unwrap();
    for window in path.windows(8) {
        let mut trial = state.clone();
        let quote =
            xone_routing::exact_out::evaluate_path(&mut trial, window, &output, funds).unwrap();
        assert_eq!(quote.amounts.len(), 9);
        assert_eq!(quote.amount_out, output);
        assert_eq!(quote.factory.is_empty(), mixed_v3);
        assert!(xone_routing::exact_out::split_family(window, true, |id| state.get(id)).is_some());
        if template.has_pancake_v2_swap() {
            for edge in window {
                let pair = &trial[&edge.pool_id];
                if pair.v3.is_some() {
                    continue;
                }
                let swap = pair.v2.as_ref().unwrap().swap.as_ref().unwrap();
                assert_eq!(swap.raw_balance0, pair.reserve0);
                assert_eq!(swap.raw_balance1, pair.reserve1);
                assert_eq!(swap.block_timestamp_last, 103);
                assert_ne!(swap.price0_cumulative_last, Amount::zero());
                assert_ne!(swap.price1_cumulative_last, Amount::zero());
            }
        }
        for edge in &path {
            assert_eq!(
                trial[&edge.pool_id] != state[&edge.pool_id],
                window.iter().any(|hop| hop.pool_id == edge.pool_id)
            );
        }
    }
    let mut trial = state.clone();
    let error =
        xone_routing::exact_out::evaluate_path(&mut trial, &path, &output, funds).unwrap_err();
    assert_eq!(error.0, "EXACT_OUT_PROTOCOL_UNSUPPORTED");
    assert_eq!(trial, state);

    if template.has_pancake_v2_swap() {
        for field in 0..3 {
            let mut mixed = state.clone();
            let pool = mixed.get_mut(&path[7].pool_id).unwrap();
            let swap = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
            match field {
                0 => swap.bank_block_number += 1,
                1 => swap.bank_block_hash = format!("0x{}", "cd".repeat(32)),
                _ => swap.bank_unix_timestamp += 1,
            }
            let mut trial = mixed.clone();
            let error =
                xone_routing::exact_out::evaluate_path(&mut trial, &path[..8], &output, funds)
                    .unwrap_err();
            assert_eq!(error.0, "V2_SWAP_SNAPSHOT_BANK");
            assert_eq!(trial, mixed);
        }
    }
}

fn pancake_pair(fixture: &serde_json::Value) -> Pool {
    let mut pool: Pool = serde_json::from_value(fixture["cases"][0]["pools"][0].clone()).unwrap();
    pool.chain_key = "evm:56".into();
    pool.pool_id = "0x16b9a82891338f9ba80e2d6970fdda79d1eb0dae".into();
    pool.token0 = "0x55d398326f99059ff775485246999027b3197955".into();
    pool.token1 = "0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c".into();
    pool.protocol = "pancake-v2".into();
    pool.adapter_version = "pancake-v2/core-1".into();
    pool.fee_numerator = 25;
    pool.fee_denominator = 10_000;
    pool.reserve0 = "8358429873201090305211044".parse().unwrap();
    pool.reserve1 = "15080309796248143580983".parse().unwrap();
    let identity = pool.v2.as_mut().unwrap();
    identity.swap = None;
    identity.factory = "0xca143ce32fe78f1f7019d7d551a6402fc5350c73".into();
    identity.code_sha256 =
        "ab89a0244c7e5a86aa8e1673b4c5b825db93bc406c7934e923ebb0a7c4548ac7".into();
    pool
}

#[test]
fn pancake_v2_estimates_match_router_at_bsc_136531065() {
    let fixture = data();
    let pool = pancake_pair(&fixture);
    let target: Amount = "1000000000000000000".parse().unwrap();
    let state = BTreeMap::from([(pool.pool_id.clone(), pool.clone())]);
    let funds = Funds {
        sender: fixture["context"]["sender"].as_str().unwrap(),
        recipient: fixture["context"]["recipient"].as_str().unwrap(),
    };
    for (tokens, expected) in [
        ([&pool.token0, &pool.token1], "555687125751832824727"),
        ([&pool.token1, &pool.token0], "1808725693337807"),
    ] {
        let path = edges(
            std::slice::from_ref(&pool),
            &tokens.map(|token| serde_json::json!(token)),
        );
        let mut trial = state.clone();
        let quote =
            xone_routing::exact_out::evaluate_path_context(&mut trial, &path, &target, None)
                .unwrap();
        assert_eq!(quote.amount_in.to_string(), expected);
        assert_eq!(quote.amount_out, target);
        let (old_in, old_out, new_in, new_out) = if path[0].zero_for_one {
            (
                &pool.reserve0,
                &pool.reserve1,
                &trial[&pool.pool_id].reserve0,
                &trial[&pool.pool_id].reserve1,
            )
        } else {
            (
                &pool.reserve1,
                &pool.reserve0,
                &trial[&pool.pool_id].reserve1,
                &trial[&pool.pool_id].reserve0,
            )
        };
        assert_eq!(new_in.0, &old_in.0 + &quote.amount_in.0);
        assert_eq!(new_out.0, &old_out.0 - &target.0);
        let mut trial = state.clone();
        assert_eq!(
            xone_routing::exact_out::evaluate_path(&mut trial, &path, &target, funds)
                .unwrap_err()
                .0,
            "EXACT_OUT_PROTOCOL_UNSUPPORTED"
        );
        assert_eq!(trial, state);
    }
}

#[test]
fn pancake_v1_uses_router_rounding_in_a_mixed_bsc_path() {
    let fixture = data();
    let template: Pool = serde_json::from_value(fixture["cases"][0]["pools"][0].clone()).unwrap();
    let token = |id| format!("0x{id:040x}");
    let pools = [("pancake-v1", 998, 1001), ("pancake-v2", 1000, 5001)]
        .into_iter()
        .enumerate()
        .map(|(index, (protocol, reserve0, reserve1))| {
            let profile = xone_domain::protocols::protocol(protocol).unwrap();
            let mut pool = template.clone();
            pool.chain_key = "evm:56".into();
            pool.pool_id = token(index + 10);
            pool.token0 = token(index + 1);
            pool.token1 = token(index + 2);
            pool.protocol = protocol.into();
            pool.adapter_version = profile.adapter.into();
            pool.fee_numerator = profile.fee_numerator;
            pool.fee_denominator = profile.fee_denominator;
            pool.reserve0 = format!("{reserve0}").parse().unwrap();
            pool.reserve1 = format!("{reserve1}").parse().unwrap();
            let state = pool.v2.as_mut().unwrap();
            state.swap = None;
            state.factory = token(index + 20);
            pool
        })
        .collect::<Vec<_>>();
    let target = "1".parse().unwrap();
    let budget = Budget {
        max_hops: 2,
        max_candidates: 8,
        max_expansions: 20,
        split_parts: 1,
    };
    let graph = Graph::build(&pools).unwrap();
    let result = xone_routing::exact_out::search(
        &graph,
        &pools,
        &pools[0].token0,
        &pools[1].token1,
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
    let best = &result.candidates[0];
    assert_eq!(
        best.amounts,
        ["2".parse().unwrap(), target.clone(), target.clone()]
    );
    assert_eq!(best.edges[0].protocol, "pancake-v1");
    assert_eq!(best.edges[1].protocol, "pancake-v2");

    let mut state = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let settled =
        xone_routing::exact_out::evaluate_path_context(&mut state, &best.edges, &target, None)
            .unwrap();
    assert_eq!(settled.amounts, best.amounts);
    assert_eq!(state[&pools[0].pool_id].reserve0.to_string(), "1000");
    assert_eq!(state[&pools[0].pool_id].reserve1.to_string(), "1000");
    assert_eq!(state[&pools[1].pool_id].reserve0.to_string(), "1001");
    assert_eq!(state[&pools[1].pool_id].reserve1.to_string(), "5000");
    assert_eq!(
        xone_protocol_math::exact_out::quote_exact_out_with_limit(
            &pools[0], &target, &target, true
        )
        .unwrap_err()
        .0,
        "EXACT_OUT_MAX_INPUT"
    );
}

#[test]
fn reserve_only_v2_uses_the_minimum_whole_input_without_funds() {
    let fixture = data();
    let mut pool: Pool = serde_json::from_value(fixture["cases"][0]["pools"][0].clone()).unwrap();
    pool.protocol = "uniswap-v2".into();
    pool.adapter_version = "uniswap-v2/1".into();
    pool.v2.as_mut().unwrap().swap = None;
    pool.reserve0 = "997".parse().unwrap();
    pool.reserve1 = "1001".parse().unwrap();
    let path = edges(
        std::slice::from_ref(&pool),
        &[
            serde_json::json!(pool.token0),
            serde_json::json!(pool.token1),
        ],
    );
    let target = "1".parse().unwrap();
    let state = BTreeMap::from([(pool.pool_id.clone(), pool)]);
    let mut trial = state.clone();
    let quote =
        xone_routing::exact_out::evaluate_path_context(&mut trial, &path, &target, None).unwrap();
    assert_eq!(quote.amount_in, target);
    assert_eq!(quote.amount_out, target);
    let funds = Funds {
        sender: fixture["context"]["sender"].as_str().unwrap(),
        recipient: fixture["context"]["recipient"].as_str().unwrap(),
    };
    let mut trial = state.clone();
    assert_eq!(
        xone_routing::exact_out::evaluate_path(&mut trial, &path, &target, funds)
            .unwrap_err()
            .0,
        "EXACT_OUT_PROTOCOL_UNSUPPORTED"
    );
    assert_eq!(trial, state);
}

#[test]
fn complete_v2_reverse_quotes_match_per_hop_repricing_on_each_fill() {
    let f = data();
    let c = f["cases"].as_array().unwrap().iter().find(|case| {
        case["path"].as_array().unwrap().len() == 4 && case["amount_out"] == "1000000000000000000"
    }).unwrap();
    let pools: Vec<Pool> = serde_json::from_value(c["pools"].clone()).unwrap();
    let path = edges(&pools, c["path"].as_array().unwrap());
    assert!(path.iter().all(|edge| edge.protocol == xone_domain::v2_swap::PROFILE));
    let funds = Funds {
        sender: f["context"]["sender"].as_str().unwrap(),
        recipient: f["context"]["recipient"].as_str().unwrap(),
    };
    let output: Amount = c["amount_out"].as_str().unwrap().parse().unwrap();
    let mut state: BTreeMap<_, _> = pools.into_iter().map(|p| (p.pool_id.clone(), p)).collect();
    let mut previous = None;
    for _ in 0..2 {
        let mut expected = state.clone();
        let mut amounts = vec![output.clone()];
        for edge in path.iter().rev() {
            let q = xone_protocol_math::exact_out::quote_exact_out(
                &expected[&edge.pool_id], amounts.last().unwrap(), edge.zero_for_one,
            ).unwrap();
            amounts.push(q.amount_in);
        }
        amounts.reverse();
        for (edge, pair) in path.iter().zip(amounts.windows(2)) {
            let q = xone_protocol_math::exact_out::quote_exact_out(
                &expected[&edge.pool_id], &pair[1], edge.zero_for_one,
            ).unwrap();
            assert_eq!(q.amount_in, pair[0]);
            expected.insert(edge.pool_id.clone(), q.next_pool);
        }
        let q = xone_routing::exact_out::evaluate_path(&mut state, &path, &output, funds).unwrap();
        assert_eq!(q.amounts, amounts);
        assert_eq!(state, expected);
        assert_ne!(previous.as_ref(), Some(&q.amount_in));
        previous = Some(q.amount_in);
    }
}

#[test]
fn reverse_targets_then_forward_state_replay_match_every_original_router_path() {
    let f = data();
    let sender = f["context"]["sender"].as_str().unwrap();
    let recipient = f["context"]["recipient"].as_str().unwrap();
    let funds = Funds { sender, recipient };
    let mut count = 0;
    for c in f["cases"].as_array().unwrap() {
        let pools: Vec<Pool> = serde_json::from_value(c["pools"].clone()).unwrap();
        let path = edges(&pools, c["path"].as_array().unwrap());
        let input_state = pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut state = input_state.clone();
        let target: Amount = c["amount_out"].as_str().unwrap().parse().unwrap();
        let q = xone_routing::exact_out::evaluate_path(&mut state, &path, &target, funds)
            .unwrap_or_else(|e| panic!("case {} {e}", c["id"]));
        assert_eq!(
            q.amount_in.to_string(),
            c["expected"]["required_input"].as_str().unwrap()
        );
        assert_eq!(q.amount_out, target);
        assert_eq!(
            serde_json::to_value(q.amounts).unwrap(),
            c["expected"]["amounts"]
        );
        let expected: Vec<Pool> = serde_json::from_value(c["expected_pools"].clone()).unwrap();
        assert_eq!(
            state,
            expected
                .into_iter()
                .map(|p| (p.pool_id.clone(), p))
                .collect(),
            "case {}",
            c["id"]
        );
        count += 1;
    }
    assert_eq!(count, 90);
}
#[test]
fn exact_out_paths_reject_token_mismatch_cycles_and_internal_wallets_atomically() {
    let f = data();
    let c = &f["cases"][0];
    let pools: Vec<Pool> = serde_json::from_value(c["pools"].clone()).unwrap();
    let path = edges(&pools, c["path"].as_array().unwrap());
    let base = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect::<BTreeMap<_, _>>();
    let input: Amount = "10003".parse().unwrap();
    let funds = Funds {
        sender: f["context"]["sender"].as_str().unwrap(),
        recipient: f["context"]["recipient"].as_str().unwrap(),
    };
    for mode in 0..4 {
        let mut bad = path.clone();
        let mut context = funds;
        match mode {
            0 => {
                bad[0].to = if bad[0].zero_for_one {
                    pools[0].token0.clone()
                } else {
                    pools[0].token1.clone()
                }
            }
            1 => bad[0].from_token = Some(pools[0].token0.clone()),
            2 => bad.push(bad[0].clone()),
            _ => context.recipient = &pools[0].pool_id,
        }
        let mut state = base.clone();
        assert!(
            xone_routing::exact_out::evaluate_path(&mut state, &bad, &input, context).is_err(),
            "mode {mode}"
        );
        assert_eq!(state, base);
    }
}
#[test]
fn reverse_candidate_search_keeps_direct_and_shared_prefix_paths_and_full_fallback() {
    let f = data();
    let pools: Vec<Pool> = serde_json::from_value(f["cases"][0]["pools"].clone()).unwrap();
    let graph = Graph::build(&pools).unwrap();
    let sell = f["identities"]["token0"]["address"].as_str().unwrap();
    let buy = f["identities"]["token2"]["address"].as_str().unwrap();
    let target: Amount = "500000000000000000000000".parse().unwrap();
    let funds = Funds {
        sender: f["context"]["sender"].as_str().unwrap(),
        recipient: f["context"]["recipient"].as_str().unwrap(),
    };
    let result = xone_routing::exact_out::search(
        &graph,
        &pools,
        sell,
        buy,
        &target,
        Budget {
            split_parts: 8,
            max_hops: 3,
            max_candidates: 16,
            max_expansions: 1000,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(funds),
        },
    )
    .unwrap();
    assert!(!result.budget_exhausted);
    assert!(result.candidates.iter().any(|p| p.edges.len() == 1));
    assert!(result.candidates.iter().any(|p| p.edges.len() == 2));
    assert!(result.candidates.iter().any(|p| p.edges.len() == 3));
    assert!(result.candidates.len() >= 3);
    let limited = xone_routing::exact_out::search(
        &graph,
        &pools,
        sell,
        buy,
        &target,
        Budget {
            split_parts: 8,
            max_hops: 3,
            max_candidates: 1,
            max_expansions: 1000,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(funds),
        },
    )
    .unwrap();
    assert!(
        limited.budget_exhausted,
        "candidate truncation must be visible"
    );
    assert_eq!(limited.candidates.len(), 1);
    assert_eq!(limited.candidates[0].edges.len(), 1);
    assert_eq!(limited.candidates[0].amount_out, target);
    let mut state = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect();
    assert!(xone_routing::exact_out::evaluate_path(
        &mut state,
        &limited.candidates[0].edges,
        &target,
        funds
    )
    .is_ok());
    let cancel = AtomicBool::new(true);
    let error = xone_routing::exact_out::search(
        &graph,
        &pools,
        sell,
        buy,
        &target,
        Budget {
            split_parts: 8,
            max_hops: 3,
            max_candidates: 16,
            max_expansions: 1000,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: Some(SearchControl {
                cancel: &cancel,
                deadline: Instant::now() + Duration::from_secs(1),
            }),
            funds: Some(funds),
        },
    )
    .unwrap_err();
    assert_eq!(error.0, "BUDGET_EXHAUSTED");
}

#[test]
fn full_cost_precedes_exact_out_pool_and_candidate_caps() {
    let f = data();
    let base: Pool = serde_json::from_value(f["cases"][0]["pools"][0].clone()).unwrap();
    let pools = [10_000, 10_500, 11_000].map(|reserve| {
        let mut p = base.clone();
        p.pool_id = format!("0x{reserve:040x}");
        p.reserve0 = reserve.to_string().parse().unwrap();
        p.reserve1 = "10000".parse().unwrap();
        let data = &mut *p;
        let state = data.v2.as_mut().unwrap().swap.as_mut().unwrap();
        state.raw_balance0 = data.reserve0.clone();
        state.raw_balance1 = data.reserve1.clone();
        p
    });
    let graph = Graph::build(&pools).unwrap();
    let run = |max_candidates, max_pools_per_hop, max_input: &str, priced: bool| {
        let target = "100".parse().unwrap();
        let limit = max_input.parse().unwrap();
        let mut calls = 0;
        let result = xone_routing::exact_out::search_with_candidate_costs(
            &graph,
            &pools,
            (&base.token0, &base.token1),
            (&target, &limit),
            Budget {
                split_parts: 1,
                max_hops: 1,
                max_candidates,
                max_expansions: 32,
            },
            SearchExecution {
                max_pools_per_hop,
                control: None,
                funds: Some(Funds {
                    sender: f["context"]["sender"].as_str().unwrap(),
                    recipient: f["context"]["recipient"].as_str().unwrap(),
                }),
            },
            Instant::now() + Duration::from_secs(5),
            |_| None,
            &mut |batch| {
                calls += 1;
                let fees = batch
                    .iter()
                    .map(|q| {
                        assert_eq!(q.output_target(), &target);
                        assert!(q.amount_in <= limit);
                        let i = pools.iter().position(|p| p.pool_id == q.edges[0].pool_id).unwrap();
                        ["50", "20", "1"][i].parse().unwrap()
                    })
                    .collect();
                Ok(priced.then_some(fees))
            },
        )
        .unwrap();
        (result, calls)
    };
    // The cheapest swap needs 102 input atoms but pays 50 in fees. The
    // third needs 112 plus one fee atom, without changing the swap input.
    for (slots, per_hop) in [(1, None), (3, Some(1))] {
        let (priced, calls) = run(slots, per_hop, "200", true);
        assert_eq!(calls, 1);
        assert_eq!(priced.candidates.len(), 1);
        assert_eq!(priced.candidates[0].edges[0].pool_id, pools[2].pool_id);
        assert_eq!(priced.candidates[0].amount_in.to_string(), "112");
        let (raw, _) = run(slots, per_hop, "200", false);
        assert_eq!(raw.candidates[0].edges[0].pool_id, pools[0].pool_id);
    }
    let (both, _) = run(2, None, "200", true);
    assert_eq!(both.candidates.len(), 2);
    assert!(both.candidates.iter().any(|q| q.edges[0].pool_id == pools[0].pool_id));
    assert!(both.candidates.iter().any(|q| q.edges[0].pool_id == pools[2].pool_id));
    let (fundable, _) = run(1, None, "110", true);
    assert_eq!(fundable.candidates[0].edges[0].pool_id, pools[1].pool_id);
    assert_eq!(run(3, None, "200", true).1, 0);
}

#[test]
fn full_order_fallback_survives_an_infeasible_small_probe() {
    // A controlled state admitted by the complete Pair model. This does not
    // claim a public historical standard-Token deficit bank.
    let f = data();
    let base: Pool = serde_json::from_value(f["cases"][0]["pools"][0].clone()).unwrap();
    let funds = Funds {
        sender: f["context"]["sender"].as_str().unwrap(),
        recipient: f["context"]["recipient"].as_str().unwrap(),
    };
    for zero in [true, false] {
        let mut pool = base.clone();
        let (rin, rout) = ("997".parse().unwrap(), "8".parse().unwrap());
        (pool.reserve0, pool.reserve1) = if zero { (rin, rout) } else { (rout, rin) };
        let state = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
        (state.raw_balance0, state.raw_balance1) = if zero {
            ("996".parse().unwrap(), "8".parse().unwrap())
        } else {
            ("8".parse().unwrap(), "996".parse().unwrap())
        };
        pool.validate().unwrap();
        let target: Amount = "4".parse().unwrap();
        assert!(xone_protocol_math::quote_exact_out(&pool, &"1".parse().unwrap(), zero).is_err());
        let full = xone_protocol_math::quote_exact_out(&pool, &target, zero).unwrap();
        assert_eq!(full.amount_in.to_string(), "1001");
        let (sell, buy) = if zero {
            (&pool.token0, &pool.token1)
        } else {
            (&pool.token1, &pool.token0)
        };
        let result = xone_routing::exact_out::search(
            &Graph::build(std::slice::from_ref(&pool)).unwrap(),
            std::slice::from_ref(&pool),
            sell,
            buy,
            &target,
            Budget {
                split_parts: 4,
                max_hops: 1,
                max_candidates: 1,
                max_expansions: 16,
            },
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: Some(funds),
            },
        )
        .unwrap();
        assert_eq!(
            result.candidates.len(),
            1,
            "a failed probe discarded a feasible whole order"
        );
        assert_eq!(result.candidates[0].amount_in, full.amount_in);
        assert_eq!(result.candidates[0].amount_out, target);
        let third = f["identities"]["token2"]["address"].as_str().unwrap();
        let mut prefix: Pool = f["cases"][0]["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| serde_json::from_value::<Pool>(p.clone()).unwrap())
            .find(|p| {
                (p.token0 == third && p.token1 == *sell) || (p.token1 == third && p.token0 == *sell)
            })
            .unwrap();
        prefix.reserve0 = "1000000".parse().unwrap();
        prefix.reserve1 = prefix.reserve0.clone();
        let data = &mut *prefix;
        let before = data.v2.as_mut().unwrap().swap.as_mut().unwrap();
        before.raw_balance0 = data.reserve0.clone();
        before.raw_balance1 = data.reserve1.clone();
        let all = vec![pool.clone(), prefix];
        let graph = Graph::build(&all).unwrap();
        let token_path = serde_json::json!([third, sell, buy]);
        let path = edges(&all, token_path.as_array().unwrap());
        let mut state = all.iter().map(|p| (p.pool_id.clone(), p.clone())).collect();
        let expected =
            xone_routing::exact_out::evaluate_path(&mut state, &path, &target, funds).unwrap();
        let result = xone_routing::exact_out::search(
            &graph,
            &all,
            third,
            buy,
            &target,
            Budget {
                split_parts: 4,
                max_hops: 2,
                max_candidates: 1,
                max_expansions: 32,
            },
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: Some(funds),
            },
        )
        .unwrap();
        assert_eq!(
            result.candidates.len(),
            1,
            "failed suffix probe hid a valid multi-hop order"
        );
        assert_eq!(result.candidates[0].amount_in, expected.amount_in);
        assert_eq!(result.candidates[0].amount_out, target);
        assert_eq!(result.candidates[0].edges.len(), 2);
    }
}
