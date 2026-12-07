use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use xone_domain::{Amount, Pool};
use xone_routing::{
    exact_out, exact_out::evaluate_path, Budget, Edge, Funds, Graph, SearchExecution,
};
fn corpus() -> Value {
    serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/singleton-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap()
}
fn edge(p: &Pool, i: usize, j: usize) -> Edge {
    let tokens = [&p.token0, &p.token1];
    Edge {
        orca_two_hop: false,
        pool_id: p.pool_id.clone(),
        protocol: p.protocol.clone(),
        zero_for_one: i == 0 && j == 1,
        from_token: None,
        to: tokens[j].clone(),
    }
}

fn funds() -> Funds<'static> {
    Funds {
        sender: "0x000000000000000000000000000000000000dead",
        recipient: "0x000000000000000000000000000000000000beef",
    }
}
#[test]
fn singleton_full_targets_replay_native_projection_and_fail_atomically() {
    for c in corpus()["cases"].as_array().unwrap() {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let i = usize::from(!c["zeroForOne"].as_bool().unwrap());
        let e = edge(&p, i, 1 - i);
        let mut state = BTreeMap::from([(p.pool_id.clone(), p.clone())]);
        let before = state.clone();
        let q = evaluate_path(
            &mut state,
            &[e],
            &c["target"].as_str().unwrap().parse().unwrap(),
            funds(),
        );
        if c["passed"] == false {
            assert!(q.is_err());
            assert_eq!(state, before);
            continue;
        }
        let q = q.unwrap();
        assert_eq!(q.amount_in.to_string(), c["requiredInput"]);
        assert_eq!(q.amount_out.to_string(), c["target"]);
        let expected: Pool = serde_json::from_value(c["after"].clone()).unwrap();
        assert_eq!(state[&p.pool_id], expected);
    }
}

#[test]
fn singleton_output_rejects_internal_manager_and_multihop_without_mutation() {
    let f = corpus();
    let c = f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["passed"] == true)
        .unwrap();
    let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
    let e = edge(&p, 0, 1);
    let target: Amount = c["target"].as_str().unwrap().parse().unwrap();
    let mut state = BTreeMap::from([(p.pool_id.clone(), p.clone())]);
    let before = state.clone();
    let vault = &p.singleton_cl.as_ref().unwrap().manager;
    assert!(evaluate_path(
        &mut state,
        std::slice::from_ref(&e),
        &target,
        Funds {
            sender: vault,
            recipient: funds().recipient
        }
    )
    .is_err());
    assert_eq!(state, before);
    let second: Pool = serde_json::from_value(f["grids"][0]["pools"][1].clone()).unwrap();
    state.insert(second.pool_id.clone(), second.clone());
    let before = state.clone();
    assert!(evaluate_path(&mut state, &[e, edge(&second, 0, 1)], &target, funds()).is_err());
    assert_eq!(state, before);
}

#[test]
fn split_discovery_keeps_singleton_prefix_and_suffix_below_the_grid() {
    let mut singleton: Pool = serde_json::from_value(corpus()["cases"][0]["pool"].clone()).unwrap();
    singleton.chain_key = "evm:1".into();
    singleton.singleton_cl.as_mut().unwrap().core.max_steps = 1;
    let token0 = singleton.token0.clone();
    let token1 = singleton.token1.clone();
    let outer = "0x0303030303030303030303030303030303030303";
    let v2 = |id, token: &str| -> Pool {
        serde_json::from_value(serde_json::json!({
            "chain_key": "evm:1",
            "pool_id": format!("0x{id:040x}"),
            "protocol": "uniswap-v2",
            "adapter_version": "uniswap-v2/1",
            "token0": token,
            "token1": outer,
            "reserve0": "1000000000000",
            "reserve1": "1000000000000",
            "fee_numerator": 3,
            "fee_denominator": 1000,
            "token_behavior": "standard",
            "v2": {
                "factory": format!("0x{:040x}", 250),
                "code_sha256": "1".repeat(64)
            }
        }))
        .unwrap()
    };
    let amount: Amount = "44000000".parse().unwrap();
    let smallest_grid_shard: Amount = "22000000".parse().unwrap();
    let budget = Budget {
        split_parts: 2,
        max_hops: 2,
        max_candidates: 4,
        max_expansions: 64,
    };
    let execution = || SearchExecution {
        max_pools_per_hop: Some(2),
        control: None,
        funds: None,
    };

    let pools = [singleton.clone(), v2(16, &token0)];
    let graph = Graph::build(&pools).unwrap();
    let exact_in = xone_routing::search_bounded_with_funds(
        &graph,
        &pools,
        &token1,
        outer,
        &amount,
        budget,
        execution(),
    )
    .unwrap();
    assert!(exact_in
        .candidates
        .iter()
        .any(|path| { path.edges.len() == 2 && path.amount_in < smallest_grid_shard }));

    let pools = [singleton, v2(17, &token1)];
    let graph = Graph::build(&pools).unwrap();
    let exact_out = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (outer, &token0),
        (&amount, &amount),
        budget,
        execution(),
        Instant::now() + Duration::from_secs(60),
    )
    .unwrap();
    assert!(exact_out
        .candidates
        .iter()
        .any(|path| { path.edges.len() == 2 && path.output_target() < &smallest_grid_shard }));
}
