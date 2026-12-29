use std::collections::BTreeMap;

use num_traits::Zero;
use xone_domain::{Amount, Pool};
use xone_routing::{exact_out, Edge, Funds};

fn curve_pool(id: &str, token0: &str, token1: &str) -> Pool {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let mut raw = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["pool"]["protocol"] == "curve-plain2-basic")
        .unwrap()["pool"]
        .clone();
    raw["pool_id"] = id.into();
    raw["token0"] = token0.into();
    raw["token1"] = token1.into();
    raw["reserve0"] = "1000000000000".into();
    raw["reserve1"] = "1000000000000000000000000".into();
    raw["stable"]["rate0"] = "1000000000000000000000000000000".into();
    raw["stable"]["rate1"] = "1000000000000000000".into();
    serde_json::from_value(raw).unwrap()
}

fn edge(pool: &Pool, from: &str) -> Edge {
    Edge {
        orca_two_hop: false,
        pool_id: pool.pool_id.clone(),
        protocol: pool.protocol.clone(),
        zero_for_one: pool.token0 == from,
        to: if pool.token0 == from {
            pool.token1.clone()
        } else {
            pool.token0.clone()
        },
        from_token: None,
    }
}

#[test]
fn curve_surplus_is_accounted_for_single_and_multi_leg_paths() {
    let p0 = curve_pool(
        "0x0000000000000000000000000000000000000101",
        "0x0000000000000000000000000000000000000001",
        "0x0000000000000000000000000000000000000002",
    );
    let p1 = curve_pool(
        "0x0000000000000000000000000000000000000102",
        "0x0000000000000000000000000000000000000002",
        "0x0000000000000000000000000000000000000003",
    );
    let p2 = curve_pool(
        "0x0000000000000000000000000000000000000104",
        "0x0000000000000000000000000000000000000003",
        "0x0000000000000000000000000000000000000004",
    );
    let mut p0 = p0;
    let mut p1 = p1;
    let mut p2 = p2;
    // Wallet-free EVM estimates are the supported quote-only multi-hop mode.
    for pool in [&mut p0, &mut p1, &mut p2] {
        pool.chain_key = "evm:1".into();
    }
    let input: Amount = "1000000".parse().unwrap();
    let exact_in = xone_protocol_math::quote_exact_in(&p0, &input, true).unwrap();
    let target = Amount(exact_in.amount_out.0 - 1u8);
    let funds = Funds {
        sender: "0x00000000000000000000000000000000000000a1",
        recipient: "0x00000000000000000000000000000000000000a2",
    };
    let mut single = BTreeMap::from([(p0.pool_id.clone(), p0.clone())]);
    let one = exact_out::evaluate_path(&mut single, &[edge(&p0, &p0.token0)], &target, funds).unwrap();
    assert_eq!(one.output_target(), &target);
    assert!(one.amount_out >= target);
    assert_eq!(one.amounts.last(), Some(&one.amount_out));
    assert_eq!(one.intermediate_surplus.len(), 0);

    let mut pools = BTreeMap::from([
        (p0.pool_id.clone(), p0.clone()),
        (p1.pool_id.clone(), p1.clone()),
        (p2.pool_id.clone(), p2.clone()),
    ]);
    let path = [
        edge(&p0, &p0.token0),
        edge(&p1, &p1.token0),
        edge(&p2, &p2.token0),
    ];
    let quote = exact_out::evaluate_path_context(&mut pools, &path, &target, None).unwrap();
    assert_eq!(quote.output_target(), &target);
    assert!(quote.amount_out >= target);
    for (token, surplus) in &quote.intermediate_surplus {
        assert!(quote.tokens.contains(token));
        assert!(!surplus.0.is_zero());
    }
    let mut replay = BTreeMap::from([
        (p0.pool_id.clone(), p0),
        (p1.pool_id.clone(), p1),
        (p2.pool_id.clone(), p2),
    ]);
    for (index, hop) in path.iter().enumerate() {
        let pool = replay.get(&hop.pool_id).unwrap().clone();
        let q = xone_protocol_math::quote_exact_out(
            &pool,
            &quote.amounts[index + 1],
            hop.zero_for_one,
        )
        .unwrap();
        assert_eq!(q.amount_in, quote.amounts[index]);
        let expected = if index + 1 == path.len() {
            quote.amount_out.clone()
        } else {
            let surplus = quote
                .intermediate_surplus
                .get(&quote.tokens[index + 1])
                .cloned()
                .unwrap_or_else(Amount::zero);
            Amount(&quote.amounts[index + 1].0 + &surplus.0)
        };
        assert_eq!(q.amount_out, expected);
        if index + 1 < path.len() {
            let surplus = &q.amount_out.0 - &quote.amounts[index + 1].0;
            let recorded = quote
                .intermediate_surplus
                .get(&quote.tokens[index + 1])
                .map(|value| value.0.clone())
                .unwrap_or_default();
            assert_eq!(recorded, surplus);
        }
        replay.insert(hop.pool_id.clone(), q.next_pool);
    }
}

#[test]
fn curve_surplus_competes_by_required_input_against_v2() {
    let mut pool = curve_pool(
        "0x0000000000000000000000000000000000000103",
        "0x0000000000000000000000000000000000000001",
        "0x0000000000000000000000000000000000000002",
    );
    pool.chain_key = "evm:1".into();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v2-exact-out.json")).unwrap();
    let mut v2: Pool = serde_json::from_value(fixture["cases"][0]["pools"][0].clone()).unwrap();
    v2.pool_id = "0x0000000000000000000000000000000000000105".into();
    v2.chain_key = "evm:1".into();
    v2.token0 = pool.token0.clone();
    v2.token1 = pool.token1.clone();
    v2.reserve0 = "1000000000000000000000000".parse().unwrap();
    v2.reserve1 = "1800000000000000000000000".parse().unwrap();
    let reserve0 = v2.reserve0.clone();
    let reserve1 = v2.reserve1.clone();
    if let Some(state) = v2.v2.as_mut().and_then(|v| v.swap.as_mut()) {
        state.raw_balance0 = reserve0;
        state.raw_balance1 = reserve1;
    }
    let target: Amount = "1000000000000000000".parse().unwrap();
    let curve_quote = exact_out::evaluate_path_context(
        &mut BTreeMap::from([(pool.pool_id.clone(), pool.clone())]),
        &[edge(&pool, &pool.token0)],
        &target,
        None,
    )
    .unwrap();
    let v2_quote = exact_out::evaluate_path_context(
        &mut BTreeMap::from([(v2.pool_id.clone(), v2.clone())]),
        &[edge(&v2, &v2.token0)],
        &target,
        None,
    )
    .unwrap();
    let pools = vec![pool, v2];
    let graph = xone_routing::Graph::build(&pools).unwrap();
    let result = exact_out::search(
        &graph,
        &pools,
        &pools[0].token0,
        &pools[0].token1,
        &target,
        xone_routing::Budget { max_hops: 1, max_candidates: 8, max_expansions: 32, split_parts: 1 },
        xone_routing::SearchExecution { max_pools_per_hop: None, control: None, funds: None },
    ).unwrap();
    let best = result.candidates.first().expect("direct Curve/V2 candidate");
    assert_eq!(
        best.amount_in,
        curve_quote.amount_in.clone().min(v2_quote.amount_in.clone())
    );
    assert!(best.amount_out >= target);
    assert!(curve_quote.amount_in != v2_quote.amount_in);
    assert!(best.amount_in < curve_quote.amount_in || best.amount_in < v2_quote.amount_in);
}
