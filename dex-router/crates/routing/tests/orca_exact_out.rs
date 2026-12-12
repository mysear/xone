use serde_json::Value;
use std::collections::BTreeMap;
use xone_domain::{Amount, Pool};
use xone_routing::{exact_out::evaluate_path, Edge, Funds};
const SENDER: &str = "9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso";
const RECIPIENT: &str = "4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE";
fn corpus() -> Value {
    serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/orca-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap()
}
fn edge(p: &Pool, zero: bool) -> Edge {
    Edge {
        orca_two_hop: false,
        from_token: None,
        protocol: p.protocol.clone(),
        pool_id: p.pool_id.clone(),
        zero_for_one: zero,
        to: if zero {
            p.token1.clone()
        } else {
            p.token0.clone()
        },
    }
}
#[test]
fn orca_routes_preserve_exact_target_and_full_native_poststate_or_rollback() {
    let f = corpus();
    let (mut full, mut rejected) = (0, 0);
    for c in f["cases"].as_array().unwrap() {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let mut map = BTreeMap::from([(p.pool_id.clone(), p.clone())]);
        let before = map.clone();
        let q = evaluate_path(
            &mut map,
            &[edge(&p, c["zeroForOne"].as_bool().unwrap())],
            &c["target"].as_str().unwrap().parse().unwrap(),
            Funds {
                sender: SENDER,
                recipient: RECIPIENT,
            },
        );
        if c["passed"] == false {
            assert!(q.is_err(), "{}", c["name"]);
            assert_eq!(map, before);
            rejected += 1;
            continue;
        }
        let q = q.unwrap_or_else(|e| panic!("{}: {}", c["name"], e.0));
        assert_eq!(q.amount_in.to_string(), c["requiredInput"]);
        assert_eq!(q.amount_out.to_string(), c["target"]);
        assert!(q.target_output.is_none());
        assert_eq!(q.factory, xone_domain::orca::PROGRAM_ID);
        assert_eq!(
            map[&p.pool_id],
            serde_json::from_value::<Pool>(c["after"].clone()).unwrap()
        );
        full += 1;
    }
    assert!(full >= 400 && rejected >= 100);
}
#[test]
fn orca_route_scope_and_internal_funds_are_explicit_and_atomic() {
    let f = corpus();
    for pair in f["pairs"].as_array().unwrap() {
        let pools: Vec<Pool> = serde_json::from_value(pair["pools"].clone()).unwrap();
        let p = &pools[0];
        let mut map = pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect::<BTreeMap<_, _>>();
        let before = map.clone();
        let amount: Amount = "1000".parse().unwrap();
        let e = evaluate_path(
            &mut map,
            &[edge(p, true), edge(&pools[1], false)],
            &amount,
            Funds {
                sender: SENDER,
                recipient: RECIPIENT,
            },
        )
        .unwrap_err();
        assert_eq!(e.0, "EXACT_OUT_PATH_CYCLE_UNSUPPORTED");
        assert_eq!(map, before);
        let state = p.orca_whirlpool.as_ref().unwrap();
        for internal in [
            &p.pool_id,
            &p.token0,
            &state.program_id,
            &state.vault0,
            &state.oracle,
            &state.whirlpools_config,
            &state.tick_arrays[0].address,
        ] {
            let e = evaluate_path(
                &mut map,
                &[edge(p, true)],
                &amount,
                Funds {
                    sender: internal,
                    recipient: RECIPIENT,
                },
            )
            .unwrap_err();
            assert_eq!(e.0, "EXACT_OUT_UNMODELED_SELF_FUNDING");
            assert_eq!(map, before);
        }
    }
}

#[test]
fn orca_native_pair_competes_with_sequential_swaps_in_both_candidate_searches() {
    use xone_domain::meteora;
    use xone_routing::{exact_out, Budget, Graph, SearchExecution};

    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/orca-adaptive-token2022-wire.json"
    ))
    .unwrap();
    let first: Pool = serde_json::from_value(fixture["snapshot"]["pools"][0].clone()).unwrap();
    let mut second = first.clone();
    let key = |byte| meteora::key(&[byte; 32], 0);
    second.pool_id = key(10);
    second.token0 = key(1);
    let data = &mut *second;
    let state = data.orca_whirlpool.as_mut().unwrap();
    state
        .adaptive
        .as_mut()
        .unwrap()
        .whirlpool
        .clone_from(&data.pool_id);
    let pool_key = [10; 32];
    let program = xone_domain::orca::PROGRAM_ID;
    state.oracle = xone_domain::meteora::pda(&[b"oracle", &pool_key], program).unwrap();
    state.vault0 = key(12);
    state.vault1 = key(13);
    // Reward mints may be shared, but their writable vaults belong to one pool.
    for (slot, reward) in state.reward_infos.iter_mut().enumerate() {
        if reward.initialized() {
            reward.vault = key(14 + slot as u8);
        }
    }
    for array in &mut state.tick_arrays {
        array.address = xone_domain::meteora::pda(
            &[b"tick_array", &pool_key, array.start_tick_index.to_string().as_bytes()],
            program,
        ).unwrap();
    }
    let tokens = state.token_2022.as_mut().unwrap();
    tokens.token0 = None;
    let intermediate = tokens.token1.as_mut().unwrap();
    intermediate
        .vault_data
        .replace_range(64..128, &"0a".repeat(32));

    let mut conflict = second.clone();
    conflict.orca_whirlpool.as_mut().unwrap().reward_infos[0].vault =
        first.orca_whirlpool.as_ref().unwrap().reward_infos[0].vault.clone();
    let excluded = xone_domain::unavailable_pool_reasons([&first, &conflict]).unwrap();
    for pool in [&first, &conflict] {
        assert_eq!(excluded[&pool.pool_id], "SOLANA_POOL_ACCOUNT_CONFLICT");
    }
    let pools = [first, second];
    let graph = Graph::build(&pools).unwrap();
    assert!(graph.excluded_pools.is_empty(), "{:?}", graph.excluded_pools);
    let budget = Budget {
        split_parts: 1,
        max_hops: 2,
        max_candidates: 4,
        max_expansions: 32,
    };
    let (sell, buy) = (&pools[0].token0, &pools[1].token0);
    let input = Amount(5_000u64.into());
    let exact_in = xone_routing::search(&graph, &pools, sell, buy, &input, budget).unwrap();
    assert_eq!(exact_in.candidates.len(), 2);
    let native = &exact_in.candidates[0];
    let sequential = &exact_in.candidates[1];
    assert!(native.edges[0].orca_two_hop && !sequential.edges[0].orca_two_hop);
    assert!(native.amount_out > sequential.amount_out);
    let pair = xone_protocol_math::orca_two_hop::quote_exact_in(
        (&pools[0], true), (&pools[1], false), &input,
    ).unwrap();
    assert!(pair.intermediate_fee > 0);
    let (trace, _) = xone_routing::evaluate_path_owned_with_trace(
        pools.iter().cloned().map(|pool| (pool.pool_id.clone(), pool)).collect(),
        &native.edges, &input, None,
    ).unwrap();
    assert_eq!(trace.intermediate_transfer_fees[&0], Amount(pair.intermediate_fee.into()));
    assert_eq!(trace.amounts[1], Amount(pair.intermediate_gross.into()));
    assert_eq!(
        serde_json::to_value(&native.edges[0]).unwrap()["orca_two_hop"],
        true
    );
    assert!(serde_json::to_value(&sequential.edges[0])
        .unwrap()
        .get("orca_two_hop")
        .is_none());

    let target = Amount(3_000u64.into());
    let funds = Funds {
        sender: SENDER,
        recipient: RECIPIENT,
    };
    let exact_out = exact_out::search(
        &graph,
        &pools,
        sell,
        buy,
        &target,
        budget,
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(funds),
        },
    )
    .unwrap();
    assert_eq!(exact_out.candidates.len(), 2);
    let native = &exact_out.candidates[0];
    let sequential = &exact_out.candidates[1];
    assert!(native.edges[0].orca_two_hop && !sequential.edges[0].orca_two_hop);
    assert!(native.amount_in < sequential.amount_in);
    assert_eq!(native.amount_out, target);
    let pair = xone_protocol_math::orca_two_hop::quote_exact_out(
        (&pools[0], true), (&pools[1], false), &target,
    ).unwrap();
    assert_eq!(native.intermediate_transfer_fees[&0], Amount(pair.intermediate_fee.into()));
    assert_eq!(native.amounts[1], Amount(pair.intermediate_gross.into()));
    assert!(sequential.intermediate_transfer_fees.is_empty());
    let mut state = pools
        .into_iter()
        .map(|pool| (pool.pool_id.clone(), pool))
        .collect::<BTreeMap<_, _>>();
    let before = state.clone();
    assert_eq!(
        evaluate_path(&mut state, &native.edges[..1], &target, funds)
            .unwrap_err()
            .0,
        "ORCA_TWO_HOP_PATH"
    );
    assert_eq!(state, before);
    assert_eq!(
        evaluate_path(&mut state, &native.edges, &target, funds)
            .unwrap()
            .amounts,
        native.amounts
    );
}
