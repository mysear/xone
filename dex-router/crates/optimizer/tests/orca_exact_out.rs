use serde_json::Value;
use std::collections::BTreeMap;
use xone_domain::{Amount, Pool};
use xone_optimizer::{
    exact_out::{evaluate_allocation, optimize, ExactOutProposal},
    OptimizationLimits,
};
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
fn orca_exact_out_compares_native_and_sequential_instructions_for_the_same_pools() {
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
    tokens
        .token1
        .as_mut()
        .unwrap()
        .vault_data
        .replace_range(64..128, &"0a".repeat(32));

    let pools = [first, second];
    let graph = Graph::build(&pools).unwrap();
    let target = Amount(3000u64.into());
    let funds = Funds {
        sender: SENDER,
        recipient: RECIPIENT,
    };
    let paths = exact_out::search(
        &graph,
        &pools,
        &pools[0].token0,
        &pools[1].token0,
        &target,
        Budget {
            split_parts: 1,
            max_hops: 2,
            max_candidates: 4,
            max_expansions: 32,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(funds),
        },
    )
    .unwrap()
    .candidates;
    assert_eq!(paths.len(), 2);
    assert!(paths[0].edges[0].orca_two_hop && !paths[1].edges[0].orca_two_hop);
    assert!(paths[0].amount_in < paths[1].amount_in);
    let best = optimize(
        &pools,
        &paths,
        &target,
        &paths[1].amount_in,
        OptimizationLimits {
            parts: 1,
            max_splits: 1,
            max_evaluations: 8,
        },
        funds,
        None,
    )
    .unwrap();
    assert_eq!(best.evaluations, 2);
    assert_eq!(best.allocation.required_input, paths[0].amount_in);
    assert!(best.allocation.routes[0].edges[0].orca_two_hop);
}
#[test]
fn orca_two_pool_optimizer_matches_independent_native_allocation_grid() {
    let f = corpus();
    assert_eq!(f["pairs"].as_array().unwrap().len(), 3);
    for pair in f["pairs"].as_array().unwrap() {
        let pools: Vec<Pool> = serde_json::from_value(pair["pools"].clone()).unwrap();
        let target: Amount = pair["target"].as_str().unwrap().parse().unwrap();
        let budget: Amount = pair["bestRequiredInput"].as_str().unwrap().parse().unwrap();
        let funds = Funds {
            sender: SENDER,
            recipient: RECIPIENT,
        };
        let mut paths = pools
            .iter()
            .map(|p| {
                let mut map = BTreeMap::from([(p.pool_id.clone(), p.clone())]);
                evaluate_path(&mut map, &[edge(p, true)], &target, funds).unwrap()
            })
            .collect::<Vec<_>>();
        // Candidate hint amounts are not authority; optimizer must reprice each allocation.
        for p in &mut paths {
            p.amount_in = "1".parse().unwrap();
        }
        let q = optimize(
            &pools,
            &paths,
            &target,
            &budget,
            OptimizationLimits {
                parts: 4,
                max_splits: 2,
                max_evaluations: 1000,
            },
            funds,
            None,
        )
        .unwrap();
        assert_eq!(q.allocation.required_input, budget);
        assert_eq!(q.allocation.gross_output(), &target);
        assert!(q.grid_exhaustive && !q.budget_exhausted);
        for row in pair["grid"].as_array().unwrap() {
            let proposals = row["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    let p: Pool = serde_json::from_value(r["pool"].clone()).unwrap();
                    ExactOutProposal {
                        edges: vec![edge(&p, true)],
                        amount_out: r["target"].as_str().unwrap().parse().unwrap(),
                    }
                })
                .collect::<Vec<_>>();
            let expected: Amount = row["requiredInput"].as_str().unwrap().parse().unwrap();
            let full = evaluate_allocation(
                &pools,
                &proposals,
                &target,
                &"18446744073709551615".parse().unwrap(),
                funds,
            )
            .unwrap();
            assert_eq!(full.required_input, expected);
        }
        let too_small: Amount = (budget.0.clone() - 1u32).to_string().parse().unwrap();
        assert!(optimize(
            &pools,
            &paths,
            &target,
            &too_small,
            OptimizationLimits {
                parts: 4,
                max_splits: 2,
                max_evaluations: 1000
            },
            funds,
            None
        )
        .is_err());
    }
}
#[test]
fn orca_shared_pool_allocations_reprice_from_prior_native_exact_output_state() {
    let f = corpus();
    for seq in f["sequences"].as_array().unwrap() {
        let steps = seq["steps"].as_array().unwrap();
        let p: Pool = serde_json::from_value(steps[0]["pool"].clone()).unwrap();
        let selected = &steps[..2];
        let target = selected
            .iter()
            .map(|c| c["target"].as_str().unwrap().parse::<u64>().unwrap())
            .sum::<u64>();
        let input = selected
            .iter()
            .map(|c| c["requiredInput"].as_str().unwrap().parse::<u64>().unwrap())
            .sum::<u64>();
        let proposals = selected
            .iter()
            .map(|c| ExactOutProposal {
                edges: vec![edge(&p, true)],
                amount_out: c["target"].as_str().unwrap().parse().unwrap(),
            })
            .collect::<Vec<_>>();
        let q = evaluate_allocation(
            &[p],
            &proposals,
            &target.to_string().parse().unwrap(),
            &input.to_string().parse().unwrap(),
            Funds {
                sender: SENDER,
                recipient: RECIPIENT,
            },
        )
        .unwrap();
        assert_eq!(q.required_input.to_string(), input.to_string());
    }
}
