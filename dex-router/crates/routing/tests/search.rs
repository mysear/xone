use xone_domain::*;
use xone_routing::*;

#[test]
fn crypto2_full_and_active_ramp_find_executable_shards_below_the_grid() {
    use xone_protocol_math::{
        curve_crypto::EXACT_IN_CAPACITY_LIMIT, multi_asset::quote_exact_in_tokens,
    };

    for fixtures in [
        include_str!("../../../test/contracts/curve-crypto-service.json"),
        include_str!("../../../test/contracts/curve-crypto-ramp-service.json"),
    ] {
        let fixtures: serde_json::Value = serde_json::from_str(fixtures).unwrap();
        let pool: Pool = serde_json::from_value(fixtures["cases"][0]["pool"].clone()).unwrap();
        let pools = std::slice::from_ref(&pool);
        let graph = Graph::build(pools).unwrap();
        // Both fixed snapshots start symmetric with unit price and 18 decimals.
        // At 200 times either reserve, the original newton_y K0_i guard fails.
        assert!(xone_protocol_math::exact_out::supports_protocol(
            &pool.protocol
        ));
        let assets = &pool.multi_asset.as_ref().unwrap().assets;
        for (i, j) in [(0, 1), (1, 0)] {
            let sell = &assets[i].token;
            let buy = &assets[j].token;
            let input = Amount::checked(&assets[i].balance.0 * 400u64).unwrap();
            let half = Amount::checked(&input.0 / 2u64).unwrap();
            for too_large in [&input, &half] {
                assert_eq!(
                    quote_exact_in_tokens(&pool, too_large, sell, buy)
                        .unwrap_err()
                        .0,
                    EXACT_IN_CAPACITY_LIMIT
                );
            }
            let result = search(
                &graph,
                pools,
                sell,
                buy,
                &input,
                Budget {
                    split_parts: 2,
                    max_hops: 1,
                    max_candidates: 4,
                    max_expansions: 32,
                },
            )
            .unwrap();
            let shard = result
                .candidates
                .first()
                .expect("a native-safe off-grid shard");
            assert!(shard.amount_in < half);
            let quote = quote_exact_in_tokens(&pool, &shard.amount_in, sell, buy).unwrap();
            assert_eq!(quote.amount_out, shard.amount_out);
            assert_eq!(quote.consumed_in, shard.amount_in);
            assert_eq!(quote.remaining_in, Amount::zero());
            quote.next_pool.validate().unwrap();
        }
    }
}

#[test]
fn crypto2_exact_out_search_selects_pool_and_replays_poststate() {
    use xone_protocol_math::multi_asset::quote_exact_in_tokens;
    use xone_routing::{exact_out, SearchExecution};
    let raw: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-crypto-service.json"
    ))
    .unwrap();
    let pool: Pool = serde_json::from_value(raw["cases"][0]["pool"].clone()).unwrap();
    let assets = &pool.multi_asset.as_ref().unwrap().assets;
    let sell = assets[0].token.clone();
    let buy = assets[1].token.clone();
    let input: Amount = "1000000000000".parse().unwrap();
    let target = quote_exact_in_tokens(&pool, &input, &sell, &buy)
        .unwrap()
        .amount_out;
    let pools = [pool.clone()];
    let graph = Graph::build(&pools).unwrap();
    let result = exact_out::search(
        &graph,
        &pools,
        &sell,
        &buy,
        &target,
        Budget {
            split_parts: 1,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 32,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
    )
    .unwrap();
    let candidate = result.candidates.first().expect("crypto pool selected");
    assert_eq!(candidate.amount_out, target);
    let mut state = std::collections::BTreeMap::from([(pool.pool_id.clone(), pool)]);
    let replay =
        exact_out::evaluate_path_context(&mut state, &candidate.edges, &target, None).unwrap();
    assert_eq!(replay.amount_in, candidate.amount_in);
    assert_eq!(replay.amount_out, candidate.amount_out);
}

#[test]
fn amount_aware_graph_finds_multiple_physical_pools() {
    let s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let g = Graph::build(&s.pools).unwrap();
    let r = search(
        &g,
        &s.pools,
        "A",
        "C",
        &"10000".parse().unwrap(),
        Budget {
            split_parts: 20,
            max_hops: 3,
            max_candidates: 32,
            max_expansions: 1000,
        },
    )
    .unwrap();
    assert!(r.candidates.len() >= 3);
    assert_eq!(r.candidates[0].tokens.last().unwrap(), "C");
    let limited = search(
        &g,
        &s.pools,
        "A",
        "C",
        &"10000".parse().unwrap(),
        Budget {
            split_parts: 20,
            max_hops: 3,
            max_candidates: 32,
            max_expansions: 1,
        },
    )
    .unwrap();
    assert!(limited.budget_exhausted);
}
#[test]
fn cancelled_search_stops_without_partial_amount() {
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    let s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let cancelled = AtomicBool::new(true);
    let result = search_bounded(
        &Graph::build(&s.pools).unwrap(),
        &s.pools,
        "A",
        "C",
        &"1000".parse().unwrap(),
        Budget {
            split_parts: 20,
            max_hops: 3,
            max_candidates: 32,
            max_expansions: 1000,
        },
        Some(SearchControl {
            cancel: &cancelled,
            deadline: Instant::now(),
        }),
    );
    assert_eq!(result.err().unwrap().0, "BUDGET_EXHAUSTED");
}

#[test]
fn mixed_v2_v3_path_uses_v3_post_state_and_exact_output() {
    let v3: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    let mut v2: Pool =
        serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap()
            .pools[0]
            .clone();
    v2.token0 = v3.token1.clone();
    v2.token1 = "C".into();
    let pools = vec![v3.clone(), v2];
    let graph = Graph::build(&pools).unwrap();
    let routes = search(
        &graph,
        &pools,
        &v3.token0,
        "C",
        &"10003".parse().unwrap(),
        Budget {
            split_parts: 20,
            max_hops: 3,
            max_candidates: 8,
            max_expansions: 100,
        },
    )
    .unwrap();
    assert_eq!(routes.candidates.len(), 1);
    assert_eq!(routes.candidates[0].edges.len(), 2);
    let mut state = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect();
    let actual = evaluate_path(
        &mut state,
        &routes.candidates[0].edges,
        &"10003".parse().unwrap(),
    )
    .unwrap();
    assert_eq!(actual, routes.candidates[0].amount_out);
    assert_ne!(
        state[&v3.pool_id].v3.as_ref().unwrap().sqrt_price_x96,
        v3.v3.as_ref().unwrap().sqrt_price_x96
    );
}

#[test]
fn mixed_dex_version_path_keeps_each_adapter_and_fee() {
    let base: Pool =
        serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap()
            .pools[0]
            .clone();
    let mut pools = Vec::new();
    for (index, name) in ["pancake-v1", "pancake-v2", "sushiswap-v2"]
        .into_iter()
        .enumerate()
    {
        let profile = xone_domain::protocols::protocol(name).unwrap();
        let mut p = base.clone();
        p.protocol = name.into();
        p.adapter_version = profile.adapter.into();
        p.fee_numerator = profile.fee_numerator;
        p.fee_denominator = profile.fee_denominator;
        p.pool_id = format!("0x{:040x}", index + 1);
        p.token0 = format!("T{index}");
        p.token1 = format!("T{}", index + 1);
        p.v2 = Some(xone_domain::protocols::V2State {
            swap: None,
            factory: format!("0x{}", "44".repeat(20)),
            code_sha256: "aa".repeat(32),
        });
        pools.push(p);
    }
    let paths = search(
        &Graph::build(&pools).unwrap(),
        &pools,
        "T0",
        "T3",
        &"10000".parse().unwrap(),
        Budget {
            split_parts: 20,
            max_hops: 3,
            max_candidates: 8,
            max_expansions: 100,
        },
    )
    .unwrap();
    assert_eq!(paths.candidates.len(), 1);
    let path = &paths.candidates[0];
    assert_eq!(
        path.edges
            .iter()
            .map(|e| e.protocol.as_str())
            .collect::<Vec<_>>(),
        vec!["pancake-v1", "pancake-v2", "sushiswap-v2"]
    );
    let mut state = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect();
    let out = evaluate_path(&mut state, &path.edges, &"10000".parse().unwrap()).unwrap();
    assert_eq!(out, path.amount_out);
    let mut corrupt = path.edges.clone();
    corrupt[0].protocol = "sushiswap-v2".into();
    assert!(evaluate_path(&mut state, &corrupt, &"10000".parse().unwrap()).is_err());
}

#[test]
fn every_unsearchable_source_row_has_an_explicit_candidate_exclusion() {
    let s: xone_domain::Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut pools = s.pools.clone();
    let mut unknown = pools[0].clone();
    unknown.pool_id = "unknown-math".into();
    unknown.protocol = "unknown-math".into();
    unknown.adapter_version = "unknown/1".into();
    let mut token = pools[0].clone();
    token.pool_id = "unknown-token".into();
    token.token_behavior = "simulation-only".into();
    pools.extend([unknown, token]);
    let graph = Graph::build(&pools).unwrap();
    assert_eq!(
        graph.excluded_pools["unknown-math"],
        "PROTOCOL_MATH_UNSUPPORTED"
    );
    assert_eq!(
        graph.excluded_pools["unknown-token"],
        "TOKEN_BEHAVIOR_UNSUPPORTED"
    );
    assert!(graph
        .adjacency
        .values()
        .flat_map(|edges| edges.iter())
        .all(|e| e.pool_id != "unknown-math" && e.pool_id != "unknown-token"));
    assert_eq!(pools.len(), 6, "canonical source rows were removed");
}
