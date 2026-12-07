use serde_json::Value;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use xone_domain::{Amount, Pool};
use xone_routing::{exact_out::evaluate_path, Budget, Edge, Funds, Graph, SearchExecution};
const SENDER: &str = "0x000000000000000000000000000000000000dead";
const RECIPIENT: &str = "0x000000000000000000000000000000000000beef";
fn corpus() -> Value {
    serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/v3-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap()
}
fn edge(p: &Pool, from: &str) -> Edge {
    let zero = p.token0 == from;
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
fn v3_split_search_uses_a_shard_below_the_first_grid_point() {
    let bank: Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-quotes.json")).unwrap();
    let fixture = bank["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "case-0-false-30000000")
        .unwrap();
    let mut shallow: Pool = serde_json::from_value(fixture["pool"].clone()).unwrap();
    shallow.v3.as_mut().unwrap().max_steps = 1;
    let mut deep = shallow.clone();
    deep.pool_id = "0x0000000000000000000000000000000000000055".into();
    let core = deep.v3.as_mut().unwrap();
    core.factory = "0x0000000000000000000000000000000000000066".into();
    core.liquidity.0 *= 2u8;
    for tick in &mut core.ticks {
        tick.liquidity_gross.0 *= 2u8;
        tick.liquidity_net = (tick.liquidity_net.parse::<i128>().unwrap() * 2).to_string();
    }
    let pools = [shallow, deep];
    let graph = Graph::build(&pools).unwrap();
    let (sell, buy) = (pools[0].token1.as_str(), pools[0].token0.as_str());
    let target = Amount(44_000_000u64.into());
    let half = Amount(22_000_000u64.into());
    let max_input = Amount(45_000_000u64.into());
    let budget = Budget {
        max_hops: 1,
        max_candidates: 2,
        max_expansions: 64,
        split_parts: 2,
    };
    let cutoff = Instant::now() + Duration::from_secs(60);
    let execution = || SearchExecution {
        max_pools_per_hop: None,
        control: None,
        funds: None,
    };

    let exact_in = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (sell, buy),
        &target,
        budget,
        execution(),
        cutoff,
    )
    .unwrap();
    assert_eq!(exact_in.split_seed.len(), 2);
    assert_eq!(
        exact_in
            .split_seed
            .iter()
            .map(|(_, amount)| &amount.0)
            .sum::<num_bigint::BigUint>(),
        target.0
    );
    assert!(exact_in.split_seed.iter().any(|(path, amount)| {
        exact_in.candidates[*path].edges[0].pool_id == pools[0].pool_id && amount < &half
    }));

    let exact_out = xone_routing::exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (sell, buy),
        (&target, &max_input),
        budget,
        execution(),
        cutoff,
    )
    .unwrap();
    let seeds = exact_out
        .candidates
        .iter()
        .filter_map(|path| path.split_seed_output.as_ref().map(|amount| (path, amount)))
        .collect::<Vec<_>>();
    assert_eq!(seeds.len(), 2);
    assert_eq!(
        seeds
            .iter()
            .map(|(_, amount)| &amount.0)
            .sum::<num_bigint::BigUint>(),
        target.0
    );
    assert!(seeds
        .iter()
        .any(|(path, amount)| path.edges[0].pool_id == pools[0].pool_id && *amount < &half));
}

#[test]
fn original_recursive_callback_two_hop_targets_match_reverse_and_forward_replay() {
    let f = corpus();
    assert_eq!(f["paths"].as_array().unwrap().len(), 4);
    for c in f["paths"].as_array().unwrap() {
        let pools: Vec<Pool> = serde_json::from_value(c["routePools"].clone()).unwrap();
        let tokens: Vec<String> = serde_json::from_value(c["routeTokens"].clone()).unwrap();
        let edges = pools
            .iter()
            .zip(&tokens)
            .map(|(p, t)| edge(p, t))
            .collect::<Vec<_>>();
        let mut map = pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect::<BTreeMap<_, _>>();
        let q = evaluate_path(
            &mut map,
            &edges,
            &c["target"].as_str().unwrap().parse().unwrap(),
            Funds {
                sender: SENDER,
                recipient: RECIPIENT,
            },
        )
        .unwrap();
        assert_eq!(q.amount_in.to_string(), c["requiredInput"]);
        assert_eq!(q.amount_out.to_string(), c["target"]);
        for expected in c["routeAfter"].as_array().unwrap() {
            let p: Pool = serde_json::from_value(expected.clone()).unwrap();
            assert_eq!(map[&p.pool_id], p);
        }
    }
}
#[test]
fn standard_v3_paths_reject_cycles_cross_factory_or_mixed_templates_without_mutation() {
    let f = corpus();
    for c in f["paths"].as_array().unwrap() {
        let pools: Vec<Pool> = serde_json::from_value(c["routePools"].clone()).unwrap();
        let tokens: Vec<String> = serde_json::from_value(c["routeTokens"].clone()).unwrap();
        let edges = pools
            .iter()
            .zip(&tokens)
            .map(|(p, t)| edge(p, t))
            .collect::<Vec<_>>();
        let target: Amount = "1000".parse().unwrap();
        let mut map = pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect::<BTreeMap<_, _>>();
        let before = map.clone();
        assert!(evaluate_path(
            &mut map,
            &[edges[0].clone(), edges[0].clone()],
            &target,
            Funds {
                sender: SENDER,
                recipient: RECIPIENT
            }
        )
        .is_err());
        assert_eq!(map, before);
        let id = pools[1].pool_id.clone();
        map.get_mut(&id).unwrap().v3.as_mut().unwrap().factory =
            "0x0000000000000000000000000000000000000001".into();
        let changed = map.clone();
        assert!(evaluate_path(
            &mut map,
            &edges,
            &target,
            Funds {
                sender: SENDER,
                recipient: RECIPIENT
            }
        )
        .is_err());
        assert_eq!(map, changed);
        for internal in [&pools[0].pool_id, &pools[0].v3.as_ref().unwrap().factory] {
            let mut m = before.clone();
            assert!(evaluate_path(
                &mut m,
                &edges,
                &target,
                Funds {
                    sender: internal,
                    recipient: RECIPIENT
                }
            )
            .is_err());
            assert_eq!(m, before);
        }
    }
}
