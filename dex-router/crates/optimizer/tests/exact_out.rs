use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use xone_domain::{Amount, Pool};
use xone_optimizer::{
    exact_out::{
        evaluate_allocation, optimize, optimize_with_costs, optimize_with_refinement_cutoff,
        ExactOutProposal,
    },
    OptimizationExecution, OptimizationLimits,
};
use xone_routing::{Budget, Edge, Funds, Graph, SearchExecution};
fn data() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../test/contracts/v2-exact-out.json")).unwrap()
}
fn path_edges(pools: &[Pool], tokens: &serde_json::Value) -> Vec<Edge> {
    tokens
        .as_array()
        .unwrap()
        .windows(2)
        .map(|pair| {
            let from = pair[0].as_str().unwrap();
            let to = pair[1].as_str().unwrap();
            let p = pools
                .iter()
                .find(|p| {
                    (p.token0 == from && p.token1 == to) || (p.token1 == from && p.token0 == to)
                })
                .unwrap();
            Edge {
                orca_two_hop: false,
                pool_id: p.pool_id.clone(),
                protocol: p.protocol.clone(),
                zero_for_one: p.token0 == from,
                to: to.into(),
                from_token: None,
            }
        })
        .collect()
}

fn with_even_reserves(pool: &Pool, value: u64) -> Pool {
    with_reserves(pool, value, value)
}

fn with_reserves(pool: &Pool, left: u64, right: u64) -> Pool {
    let mut pool = pool.clone();
    pool.reserve0 = Amount(left.into());
    pool.reserve1 = Amount(right.into());
    let data = &mut *pool;
    let swap = data.v2.as_mut().unwrap().swap.as_mut().unwrap();
    swap.raw_balance0 = data.reserve0.clone();
    swap.raw_balance1 = data.reserve1.clone();
    pool
}

#[test]
fn funded_avalanche_lfj_replays_shared_bins_oracle_and_surplus_after_v3_prefixes() {
    use xone_routing::exact_out::{evaluate_path, mixed_pair_v3_factories};
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/lfj-exact-out.json"
    )).unwrap();
    let v3: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/v3-exact-out.json"
    )).unwrap();
    let (factory, uni) = mixed_pair_v3_factories("evm:43114").unwrap();
    let address = |id: u32| format!("0x{id:040x}");
    let prefix = |id, a: String, b: String| {
        let mut pool: Pool = serde_json::from_value(v3["cases"][0]["pool"].clone()).unwrap();
        pool.chain_key = "evm:43114".into();
        pool.pool_id = address(id);
        pool.token0 = a;
        pool.token1 = b;
        let s = pool.v3.as_mut().unwrap();
        s.factory = uni.into();
        s.factory_code_sha256 = "8e2e7189ed878d23159e2f650684b91220a4a69e433c59cf298653302b813b1b".into();
        pool
    };
    // Preserve the original non-sorted X/Y order and all accounting fields.
    let bound = |value: &serde_json::Value| {
        let mut pool: Pool = serde_json::from_value(value.clone()).unwrap();
        pool.chain_key = "evm:43114".into();
        let p = &mut *pool;
        let s = p.lfj.as_mut().unwrap();
        s.factory = factory.into();
        s.factory_code_sha256 = "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6".into();
        s.implementation = "0xee5a90098b270596ec35d637b30d908c862c86df".into();
        s.implementation_code_sha256 = "4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c".into();
        s.code_sha256 = xone_domain::lfj::clone_sha256(
            &s.implementation, &p.token0, &p.token1, s.bin_step,
        ).unwrap();
        pool
    };
    let funds = Funds {
        sender: vectors["deployment"]["sender"].as_str().unwrap(),
        recipient: vectors["deployment"]["recipient"].as_str().unwrap(),
    };
    let mut checked = 0;
    for seq in vectors["sequences"].as_array().unwrap() {
        let shared = bound(&seq["pool"]);
        let (mid, buy) = if seq["steps"][0]["zero_for_one"] == true {
            (&shared.token0, &shared.token1)
        } else {
            (&shared.token1, &shared.token0)
        };
        let mut delivered = Amount::zero();
        let pools = vec![
            prefix(101, address(1), mid.clone()),
            prefix(102, address(1), address(2)),
            prefix(103, address(2), mid.clone()),
            prefix(104, address(2), address(3)),
            prefix(105, address(3), mid.clone()),
            shared.clone(),
        ];
        let mut state = pools.iter().map(|p| (p.pool_id.clone(), p.clone())).collect::<BTreeMap<_, _>>();
        let mut proposals = Vec::new();
        let mut total = Amount::zero();
        let mut input = Amount::zero();
        for (i, tokens) in [
            serde_json::json!([address(1), mid, buy]),
            serde_json::json!([address(1), address(2), mid, buy]),
            serde_json::json!([address(1), address(2), address(3), mid, buy]),
        ].iter().enumerate() {
            let step = &seq["steps"][i];
            let edges = path_edges(&pools, tokens);
            let amount_out: Amount = serde_json::from_value(step["target_output"].clone()).unwrap();
            let quote = evaluate_path(&mut state, &edges, &amount_out, funds).unwrap();
            assert!(quote.factory.is_empty());
            assert_eq!(quote.amount_out.to_string(), step["actual_output"]);
            assert_eq!(quote.output_target(), &amount_out);
            delivered.0 += &quote.amount_out.0;
            assert_eq!(quote.amounts[edges.len()-1].to_string(), step["required_input"]);
            assert_eq!(state[&shared.pool_id], bound(&step["actual_pool"]));
            total.0 += &amount_out.0;
            input.0 += &quote.amount_in.0;
            proposals.push(ExactOutProposal { edges, amount_out });
            checked += 1;
        }
        let run = |pools: &[Pool]| evaluate_allocation(pools, &proposals, &total, &input, funds);
        let allocation = run(&pools).unwrap();
        assert_eq!(allocation.required_input, input);
        assert_eq!(allocation.gross_output(), &delivered);
        let mut invalid = pools.clone();
        invalid.last_mut().unwrap().lfj.as_mut().unwrap().code_sha256 = "a".repeat(64);
        assert_eq!(run(&invalid).unwrap_err().0, "EXACT_OUT_PATH_PROTOCOL");
    }
    assert_eq!(checked, 18);
}

#[test]
fn funded_volatile_split_groups_only_complete_matching_deployments() {
    use xone_optimizer::exact_out::ordered_grid_scope_with_funds;
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let mut raw = fixture["cases"]
        .as_array().unwrap().iter()
        .find(|case| case["pool"]["protocol"] == "aerodrome-v2-volatile").unwrap()["pool"].clone();
    raw["chain_key"] = "evm:8453".into();
    raw["stable"]["factory"] = "0x420dd381b31aef6683db6b902084cb0ffece40da".into();
    raw["stable"]["implementation"] = "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7".into();
    raw["stable"]["implementation_code_sha256"] = "c".repeat(64).into();
    raw["stable"]["raw_balance0"] = raw["reserve0"].clone();
    raw["stable"]["raw_balance1"] = raw["reserve1"].clone();
    let template: Pool = serde_json::from_value(raw).unwrap();
    let address = |id: u32| format!("0x{id:040x}");
    let pools = [(1, 3), (1, 2), (2, 3)].into_iter().enumerate().map(|(i, (a, b))| {
        let mut pool = template.clone();
        pool.pool_id = address(100 + i as u32);
        pool.token0 = address(a);
        pool.token1 = address(b);
        pool
    }).collect::<Vec<_>>();
    let proposals = [vec![1, 3], vec![1, 2, 3]].map(|ids| {
        let tokens = serde_json::json!(ids.into_iter().map(address).collect::<Vec<_>>());
        ExactOutProposal { edges: path_edges(&pools, &tokens), amount_out: Amount(10u64.into()) }
    });
    let sender = address(51);
    let recipient = address(52);
    let output = Amount(20u64.into());
    let run = |state: &[Pool]| evaluate_allocation(
        state, &proposals, &output, &Amount(100u64.into()), Funds { sender: &sender, recipient: &recipient },
    );
    let scope = |state: &[Pool], funded| ordered_grid_scope_with_funds(
        state, proposals.iter().map(|p| p.edges.as_slice()), &output,
        OptimizationLimits { parts: 4, max_splits: 2, max_evaluations: 100 }, funded,
    );
    assert_eq!(run(&pools).unwrap().routes.len(), 2);
    assert_eq!(scope(&pools, true), (8, true, 2));
    for change in 0..5 {
        let mut altered = pools.clone();
        let state = altered[0].stable.as_mut().unwrap();
        match change {
            0 => state.implementation_code_sha256 = "d".repeat(64),
            1 => state.factory_code_sha256 = "e".repeat(64),
            2 => {
                state.implementation.clear();
                state.implementation_code_sha256.clear();
            }
            3 => state.factory = address(99),
            _ => {
                state.raw_balance0 = None;
                state.raw_balance1 = None;
            }
        }
        assert_eq!(run(&altered).unwrap_err().0, "EXACT_OUT_INCOMPATIBLE_SPLIT");
        assert_eq!(scope(&altered, true), (2, true, 1));
        assert_eq!(scope(&altered, false), (8, true, 2));
    }

    // Each V3 tier can join either deployment, but cannot connect two
    // distinct V2 deployments in one plan. Pure V3 orders count only once.
    let corpus: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-exact-out.json")).unwrap();
    let mut v3: Pool = serde_json::from_value(corpus["cases"][0]["pool"].clone()).unwrap();
    v3.chain_key = "evm:8453".into();
    v3.token0 = address(1);
    v3.token1 = address(3);
    v3.pool_id = address(103);
    let state = v3.v3.as_mut().unwrap();
    state.factory = "0x33128a8fc17869897dce68ed026d694621f6fdfd".into();
    state.factory_code_sha256 = "8545609892cc8d7d608dd4420ee110ab98448730570824fb029228e33846d28c".into();
    let mut tier = v3.clone();
    tier.pool_id = address(104);
    tier.fee_numerator = 500;
    let mut mixed = pools.clone();
    mixed.extend([v3, tier]);
    for pool in &mut mixed[1..3] {
        pool.stable.as_mut().unwrap().factory_code_sha256 = "e".repeat(64);
    }
    let v3_leg = |i: usize| ExactOutProposal {
        edges: path_edges(&mixed[i..=i], &serde_json::json!([address(1), address(3)])),
        amount_out: Amount(10u64.into()),
    };
    let routes = [proposals[0].clone(), v3_leg(3), proposals[1].clone(), v3_leg(4)];
    let grid = |cap| ordered_grid_scope_with_funds(
        &mixed, routes.iter().map(|r| r.edges.as_slice()), &output,
        OptimizationLimits { parts: 4, max_splits: 4, max_evaluations: cap }, true,
    );
    assert_eq!(grid(70), (70, true, 3)); // 39 + 39 - 8
    assert_eq!(grid(69), (70, false, 3));
    let evaluate = |state: &[Pool], legs: &[ExactOutProposal]| evaluate_allocation(
        state, legs, &Amount((10u64 * legs.len() as u64).into()), &Amount(100u64.into()),
        Funds { sender: &sender, recipient: &recipient },
    );
    assert_eq!(evaluate(&mixed, &routes[..3]).unwrap_err().0, "EXACT_OUT_INCOMPATIBLE_SPLIT");
    let tiers = [routes[0].clone(), routes[1].clone(), routes[3].clone()];
    assert_eq!(evaluate(&mixed, &tiers).unwrap().routes.len(), 3);
    let mut invalid = mixed.clone();
    invalid[4].fee_numerator = invalid[3].fee_numerator;
    assert_eq!(evaluate(&invalid, &tiers).unwrap_err().0, "EXACT_OUT_INVALID_PAIR_SPLIT");
    let mut invalid = mixed.clone();
    invalid[3].v3.as_mut().unwrap().factory_code_sha256 = "d".repeat(64);
    assert_eq!(evaluate(&invalid, &tiers).unwrap_err().0, "EXACT_OUT_INCOMPATIBLE_SPLIT");
    assert_eq!(evaluate(&invalid, &tiers[1..]).unwrap().routes.len(), 2);
}

#[test]
fn independent_lm_and_uniswap_v3_legs_retain_general_split_support() {
    let load = |corpus: &str| -> Pool {
        let cases: serde_json::Value = serde_json::from_str(corpus).unwrap();
        serde_json::from_value(cases["cases"][0]["pool"].clone()).unwrap()
    };
    let lm = load(include_str!("../../../test/contracts/pancake-bsc4-exact-out.json"));
    let mut other = load(include_str!("../../../test/contracts/v3-exact-out.json"));
    other.token0 = lm.token0.clone();
    other.token1 = lm.token1.clone();
    other.v3.as_mut().unwrap().factory = "0x0000000000000000000000000000000000000100".into();
    let tokens = serde_json::json!([lm.token0, lm.token1]);
    let pools = [lm, other];
    let proposals = pools.each_ref().map(|pool| ExactOutProposal {
        edges: path_edges(std::slice::from_ref(pool), &tokens),
        amount_out: Amount(10u64.into()),
    });
    let funds = Funds {
        sender: "0x0000000000000000000000000000000000000051",
        recipient: "0x0000000000000000000000000000000000000052",
    };
    let allocation = evaluate_allocation(
        &pools, &proposals, &Amount(20u64.into()), &Amount(1_000_000u64.into()), funds,
    ).unwrap();
    assert_eq!(allocation.routes.len(), 2);
    assert!(!xone_routing::exact_out::uses_bsc_lm_paths(
        allocation.routes.iter().map(|route| route.edges.as_slice())
    ));
}

#[test]
fn funded_base_slipstream_paths_carry_origin_fees_rewards_and_observations() {
    use xone_routing::exact_out::{evaluate_path, BASE_SLIPSTREAM_FACTORY};
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/slipstream-exact-out.json"
    )).unwrap();
    // Bind synthetic routes to the Base deployment without changing curve,
    // reward, fee or observation inputs in the original contract vectors.
    let bound = |value: &serde_json::Value| {
        let mut pool: Pool = serde_json::from_value(value.clone()).unwrap();
        pool.chain_key = "evm:8453".into();
        let s = pool.slipstream_context.as_mut().unwrap();
        s.core.factory = BASE_SLIPSTREAM_FACTORY.into();
        s.core.factory_code_sha256 = "29a4d3127bb351bd76ca8a358395d1fab8e78e412e2a6bd126b929fe848354b6".into();
        s.core.implementation = "0xec8e5342b19977b4ef8892e02d8daecfa1315831".into();
        s.core.code_sha256 = "7fa75bb1ddfc1d399be748d957471bb8246b0bc09e19dd057b666eecb1dd93c2".into();
        s.swap_fee_module.factory = BASE_SLIPSTREAM_FACTORY.into();
        s.unstaked_fee_module.factory = BASE_SLIPSTREAM_FACTORY.into();
        pool
    };
    let address = |id: u32| format!("0x{id:040x}");
    let recipient = address(52);
    let funds = Funds { sender: vectors["deployment"]["sender"].as_str().unwrap(), recipient: &recipient };
    let mut checked = 0;
    for seq in vectors["sequences"].as_array().unwrap() {
        let shared = bound(&seq["pool"]);
        let (mid, buy) = if seq["steps"][0]["zero_for_one"] == true {
            (&shared.token0, &shared.token1)
        } else {
            (&shared.token1, &shared.token0)
        };
        // Two ordered fills of a single Base pool are still a valid legacy
        // order. Cross-factory split validation would reject the repeated path.
        let one = std::slice::from_ref(&shared);
        let direct = path_edges(one, &serde_json::json!([mid, buy]));
        let mut target = Amount::zero();
        let mut paid = Amount::zero();
        let repeated = [0usize, 1].map(|i| {
            let step = &seq["steps"][i];
            let amount_out: Amount = serde_json::from_value(step["target_output"].clone()).unwrap();
            let consumed: Amount = serde_json::from_value(step["consumed_in"].clone()).unwrap();
            target.0 += &amount_out.0;
            paid.0 += consumed.0;
            ExactOutProposal { edges: direct.clone(), amount_out }
        });
        let filled = evaluate_allocation(one, &repeated, &target, &paid, funds).unwrap();
        assert_eq!(filled.routes.len(), 2);
        assert_eq!(filled.required_input, paid);
        assert!(!xone_routing::exact_out::uses_base_slipstream_paths(
            filled.routes.iter().map(|r| r.edges.as_slice())
        ));
        let prefix = |id, a: String, b: String| {
            let mut pool = shared.clone();
            pool.pool_id = address(id);
            pool.token0 = a;
            pool.token1 = b;
            let s = pool.slipstream_context.as_mut().unwrap();
            s.gauge = address(id + 100);
            s.voter_gauge = s.gauge.clone();
            pool
        };
        let pools = vec![
            prefix(101, address(1), mid.clone()),
            prefix(102, address(1), address(2)),
            prefix(103, address(2), mid.clone()),
            prefix(104, address(2), address(3)),
            prefix(105, address(3), mid.clone()),
            shared.clone(),
        ];
        let mut state = pools.iter().map(|p| (p.pool_id.clone(), p.clone())).collect::<BTreeMap<_, _>>();
        let mut proposals = Vec::new();
        let mut total = Amount::zero();
        let mut input = Amount::zero();
        for (i, tokens) in [
            serde_json::json!([address(1), mid, buy]),
            serde_json::json!([address(1), address(2), mid, buy]),
            serde_json::json!([address(1), address(2), address(3), mid, buy]),
        ].iter().enumerate() {
            let step = &seq["steps"][i];
            let edges = path_edges(&pools, tokens);
            let amount_out: Amount = serde_json::from_value(step["target_output"].clone()).unwrap();
            let quote = evaluate_path(&mut state, &edges, &amount_out, funds).unwrap();
            assert_eq!(quote.factory, BASE_SLIPSTREAM_FACTORY);
            assert_eq!(quote.amounts[edges.len()-1].to_string(), step["consumed_in"]);
            assert_eq!(state[&shared.pool_id], bound(&step["expected_pool"]));
            total.0 += &amount_out.0;
            input.0 += &quote.amount_in.0;
            proposals.push(ExactOutProposal { edges, amount_out });
            checked += 1;
        }
        let run = |pools: &[Pool]| evaluate_allocation(pools, &proposals, &total, &input, funds);
        assert_eq!(run(&pools).unwrap().required_input, input);
        let mut invalid = pools.clone();
        invalid[0].slipstream_context.as_mut().unwrap().block_number += 1;
        assert_eq!(run(&invalid).unwrap_err().0, "SLIPSTREAM_SNAPSHOT_BANK");
        let mut invalid = pools.clone();
        invalid[0].slipstream_context.as_mut().unwrap().nft = shared.pool_id.clone();
        assert_eq!(run(&invalid).unwrap_err().0, "EXACT_OUT_EXECUTION_ACCOUNT_ALIAS");
    }
    assert_eq!(checked, 12);
}

#[test]
fn funded_shared_bsc_lm_replays_original_exact_out_ledger_after_each_prefix() {
    use xone_domain::{v2_swap, v3};
    use xone_routing::exact_out::evaluate_path;

    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/pancake-bsc4-exact-out.json"
    )).unwrap();
    // Synthetic deployment bindings only. Leave all contract arithmetic,
    // migration flags, observations and reward values from the vectors intact.
    let bound = |value: &serde_json::Value| {
        let mut pool: Pool = serde_json::from_value(value.clone()).unwrap();
        pool.chain_key = "evm:56".into();
        let ledger = &mut pool.pancake_bsc_lm.as_mut().unwrap().ledger;
        ledger.core.factory = v3::PANCAKE_V3_BSC_FACTORY.into();
        ledger.core.factory_code_sha256 = v3::PANCAKE_V3_BSC_FACTORY_SHA256.into();
        ledger.master_chef.address = "0x556b9306565093c855aea9ae92a594704c2cd59e".into();
        ledger.master_chef.code_sha256 =
            "00995b24b10370a4827f027d75a5e670dd0fba0e2bf67da3d39f718bced9e217".into();
        ledger.lm.master_chef = ledger.master_chef.address.clone();
        pool
    };
    let template: Pool = serde_json::from_value(data()["grid"]["pools"][0].clone()).unwrap();
    let address = |id: u32| format!("0x{id:040x}");
    let sender = address(51);
    let recipient = address(52);
    let funds = Funds { sender: &sender, recipient: &recipient };
    for sequence in vectors["sequences"].as_array().unwrap() {
        let lm = bound(&sequence["pool"]);
        let ledger = &lm.pancake_bsc_lm.as_ref().unwrap().ledger;
        let prefix = |id, a, b| {
            let mut pool = with_even_reserves(&template, 1_000_000_000_000_000);
            pool.chain_key = "evm:56".into();
            pool.protocol = "pancake-v2".into();
            pool.adapter_version = "pancake-v2/core-1".into();
            pool.token0 = a;
            pool.token1 = b;
            pool.pool_id = address(id);
            pool.fee_numerator = 25;
            pool.fee_denominator = 10000;
            let pair = pool.v2.as_mut().unwrap();
            pair.factory = v2_swap::PANCAKE_FACTORY.into();
            pair.code_sha256 = v2_swap::PANCAKE_PAIR_CODE_SHA256.into();
            let swap = pair.swap.as_mut().unwrap();
            swap.factory_code_sha256 = v2_swap::PANCAKE_FACTORY_CODE_SHA256.into();
            swap.bank_block_number = ledger.block_number;
            swap.bank_block_hash = ledger.block_hash.clone();
            swap.bank_unix_timestamp = ledger.timestamp;
            swap.block_timestamp_last = u32::try_from(ledger.timestamp - 1).unwrap();
            pool
        };
        let pools = vec![
            prefix(101, address(1), lm.token0.clone()),
            prefix(102, address(1), address(2)),
            prefix(103, address(2), lm.token0.clone()),
            lm.clone(),
        ];
        let mut state = pools.iter().map(|p| (p.pool_id.clone(), p.clone())).collect::<BTreeMap<_, _>>();
        let mut proposals = Vec::new();
        let mut total = Amount::zero();
        for (i, tokens) in [
            serde_json::json!([address(1), lm.token0, lm.token1]),
            serde_json::json!([address(1), address(2), lm.token0, lm.token1]),
        ].iter().enumerate() {
            let step = &sequence["steps"][i];
            assert_eq!(step["zero_for_one"], true);
            let edges = path_edges(&pools, tokens);
            let amount_out: Amount = serde_json::from_value(step["target_output"].clone()).unwrap();
            let quote = evaluate_path(&mut state, &edges, &amount_out, funds).unwrap();
            assert_eq!(quote.amounts[edges.len()-1].to_string(), step["consumed_in"]);
            assert_eq!(state[&lm.pool_id], bound(&step["expected_pool"]));
            total.0 += &amount_out.0;
            proposals.push(ExactOutProposal { edges, amount_out });
        }
        let run = |pools: &[Pool]| evaluate_allocation(
            pools, &proposals, &total, &Amount(1_000_000_000_000u64.into()), funds,
        );
        let result = run(&pools).unwrap();
        for (i, route) in result.routes.iter().enumerate() {
            assert_eq!(route.amounts[route.edges.len()-1].to_string(), sequence["steps"][i]["consumed_in"]);
        }
        let mut invalid = pools.clone();
        invalid[0].v2.as_mut().unwrap().swap.as_mut().unwrap().bank_block_number += 1;
        assert_eq!(run(&invalid).unwrap_err().0, "BSC4_SNAPSHOT_BANK");

        // A second registered LM pool has its own PID and migration chain.
        let mut second = lm.clone();
        second.token0 = address(1);
        second.token1 = lm.token0.clone();
        second.pool_id = address(201);
        let second_data = &mut *second;
        let s = second_data.pancake_bsc_lm.as_mut().unwrap();
        s.ledger.lm.pool = second_data.pool_id.clone();
        s.ledger.lm.address = address(202);
        for (index, p) in s.predecessors.iter_mut().enumerate() {
            p.address = address(203 + u32::try_from(index).unwrap());
        }
        let chef = &mut s.ledger.master_chef;
        chef.pool_address = second_data.pool_id.clone();
        chef.pool_token0 = second_data.token0.clone();
        chef.pool_token1 = second_data.token1.clone();
        chef.pool_pid = Amount(2u64.into());
        let mut pair = [second, lm.clone()];
        let edges = path_edges(&pair, &serde_json::json!([address(1), lm.token0, lm.token1]));
        let replay = |pair: &[Pool]| {
            let mut state = pair.iter().map(|p| (p.pool_id.clone(), p.clone())).collect();
            evaluate_path(&mut state, &edges, &proposals[0].amount_out, funds)
        };
        replay(&pair).unwrap();
        pair[0].pancake_bsc_lm.as_mut().unwrap().ledger.master_chef.weth = address(301);
        assert_eq!(replay(&pair).unwrap_err().0, "PANCAKE_LM_SHARED_READONLY_CONFLICT");
    }
}

#[test]
fn funded_pancake_split_binds_disjoint_paths_to_one_bank_and_factory() {
    use xone_domain::v2_swap::{PANCAKE_FACTORY, PANCAKE_FACTORY_CODE_SHA256, PANCAKE_PAIR_CODE_SHA256};
    use xone_optimizer::exact_out::ordered_grid_scope_with_funds;

    let template: Pool = serde_json::from_value(data()["grid"]["pools"][0].clone()).unwrap();
    let address = |id: u32| format!("0x{id:040x}");
    let pools = [(1, 3), (1, 2), (2, 3)].into_iter().enumerate().map(|(i, (a, b))| {
        let mut pool = with_even_reserves(&template, 1000);
        pool.chain_key = "evm:56".into();
        pool.protocol = "pancake-v2".into();
        pool.adapter_version = "pancake-v2/core-1".into();
        pool.token0 = address(a);
        pool.token1 = address(b);
        pool.pool_id = address(100 + i as u32);
        pool.fee_numerator = 25;
        pool.fee_denominator = 10000;
        let pair = pool.v2.as_mut().unwrap();
        pair.factory = PANCAKE_FACTORY.into();
        pair.code_sha256 = PANCAKE_PAIR_CODE_SHA256.into();
        pair.swap.as_mut().unwrap().factory_code_sha256 = PANCAKE_FACTORY_CODE_SHA256.into();
        pool
    }).collect::<Vec<_>>();
    let proposal = |tokens| ExactOutProposal {
        edges: path_edges(&pools, &tokens),
        amount_out: Amount(10u64.into()),
    };
    let direct = proposal(serde_json::json!([address(1), address(3)]));
    let via = proposal(serde_json::json!([address(1), address(2), address(3)]));
    let sender = address(51);
    let recipient = address(52);
    let output = Amount(20u64.into());
    let run = |state: &[Pool], proposals: &[ExactOutProposal]| evaluate_allocation(
        state, proposals, &output, &Amount(100u64.into()), Funds { sender: &sender, recipient: &recipient },
    );
    let routes = [direct.clone(), via.clone()];
    assert_eq!(run(&pools, &routes).unwrap().required_input, Amount(23u64.into()));
    assert!(run(&pools, &[direct.clone(), direct.clone()]).is_err());
    let mut changed = pools.clone();
    changed[0].v2.as_mut().unwrap().swap.as_mut().unwrap().bank_block_number += 1;
    assert_eq!(run(&changed, &routes).unwrap_err().0, "V2_SWAP_SNAPSHOT_BANK");
    let mut alias = pools.clone();
    alias[0].pool_id = address(2);
    let mut bad = routes.clone();
    bad[0].edges[0].pool_id = address(2);
    assert_eq!(run(&alias, &bad).unwrap_err().0, "EXACT_OUT_EXECUTION_ACCOUNT_ALIAS");

    let mut other = direct.clone();
    other.edges[0].protocol = "pancake-v3".into();
    let mut second = via.clone();
    for edge in &mut second.edges {
        edge.protocol = "pancake-v3".into();
    }
    assert!(run(&pools, &[direct.clone(), second.clone()]).is_err());
    let candidates = [direct, via, other, second];
    let scope = |funded| ordered_grid_scope_with_funds(
        &pools, candidates.iter().map(|path| path.edges.as_slice()), &output,
        OptimizationLimits { parts: 4, max_splits: 4, max_evaluations: 500 }, funded,
    );
    // Two families each contribute two whole routes plus 2 * 3 ordered splits.
    assert_eq!(scope(true), (16, true, 2));
    assert_eq!(scope(false), (136, true, 4));
}

#[test]
fn mixed_families_do_not_displace_shared_capacity_or_pending_integer_orders() {
    use xone_domain::v2_swap::{PANCAKE_FACTORY, PANCAKE_FACTORY_CODE_SHA256, PANCAKE_PAIR_CODE_SHA256};
    let template: Pool = serde_json::from_value(data()["grid"]["pools"][0].clone()).unwrap();
    let address = |id: u32| format!("0x{id:040x}");
    let amount = |x: u64| Amount(x.into());
    let mut pools = Vec::new();
    for (a, b) in [(1, 2), (2, 9), (2, 3), (3, 9), (1, 4), (4, 9), (4, 5), (5, 9)] {
        let mut pool = with_even_reserves(&template, 10_000);
        pool.chain_key = "evm:56".into();
        pool.token0 = address(a);
        pool.token1 = address(b);
        pool.pool_id = address(100 + a * 10 + b);
        if a >= 4 || b == 4 {
            pool.protocol = "pancake-v2".into();
            pool.adapter_version = "pancake-v2/core-1".into();
            pool.fee_numerator = 25;
            pool.fee_denominator = 10000;
            let pair = pool.v2.as_mut().unwrap();
            pair.factory = PANCAKE_FACTORY.into();
            pair.code_sha256 = PANCAKE_PAIR_CODE_SHA256.into();
            pair.swap.as_mut().unwrap().factory_code_sha256 = PANCAKE_FACTORY_CODE_SHA256.into();
        }
        pools.push(pool);
    }
    let sender = address(51);
    let recipient = address(52);
    let funds = Some(Funds { sender: &sender, recipient: &recipient });
    let state = pools.iter().map(|pool| (pool.pool_id.clone(), pool.clone())).collect();
    let snapshot = xone_routing::exact_out::ExactOutSnapshot::new(&state, funds).unwrap();
    let run = |targets: [u64; 4], max_evaluations| {
        let paths = [vec![1, 2, 9], vec![1, 4, 9], vec![1, 4, 5, 9], vec![1, 2, 3, 9]]
            .into_iter().zip(targets).map(|(ids, target)| {
                let tokens = serde_json::json!(ids.into_iter().map(address).collect::<Vec<_>>());
                snapshot.quote(&path_edges(&pools, &tokens), &amount(target)).unwrap()
            }).collect::<Vec<_>>();
        optimize_with_refinement_cutoff(
            &pools, &paths, &amount(100), &amount(1000),
            OptimizationLimits { parts: 1, max_splits: 2, max_evaluations },
            OptimizationExecution { budget: None, funds }, Instant::now() + Duration::from_secs(10),
        ).unwrap()
    };
    // The only seed covering 100 is General 80 + General 20. Both Pancake
    // probes would greedily claim the final slot if families were combined.
    let result = run([80, 25, 25, 20], 1);
    assert_eq!(result.allocation.routes.len(), 2);
    assert!(result.allocation.routes.iter().all(|route| route.edges[0].protocol == template.protocol));
    assert_eq!(result.evaluations, 1);
    // A one-part grid spends four evaluations on singles. The first remaining
    // integer replay must be in-family, with one legal pending witness.
    let result = run([100; 4], 5);
    assert_eq!(result.evaluations, 5);
    assert_eq!(result.off_grid_evaluations, 1);
    assert_eq!(result.off_grid_pending, 1);
    assert!(result.budget_exhausted);
}

#[test]
fn retained_pair_can_use_two_routes_other_than_the_whole_order_fallback() {
    let template: Pool = serde_json::from_value(data()["grid"]["pools"][0].clone()).unwrap();
    let pools = [(1000, 1000), (70, 145), (70, 145), (1000, 500)]
        .into_iter().enumerate().map(|(i, (left, right))| {
            let mut pool = with_reserves(&template, left, right);
            pool.pool_id = format!("0x{:040x}", 0x1000 + i);
            pool
        }).collect::<Vec<_>>();
    let graph = Graph::build(&pools).unwrap();
    let endpoints = (pools[0].token0.as_str(), pools[0].token1.as_str());
    let total = Amount(100u64.into());
    let max_input = Amount(250u64.into());
    let deadline = Instant::now() + Duration::from_secs(10);
    let refinement = xone_routing::SplitRefinement { cutoff: deadline, max_splits: 2 };
    let execution = || SearchExecution { control: None, funds: None, max_pools_per_hop: None };
    let optimization = || OptimizationExecution { budget: None, funds: None };
    let limits = OptimizationLimits { parts: 1, max_splits: 2, max_evaluations: 2 };
    let best_pools = BTreeSet::from([pools[1].pool_id.as_str(), pools[2].pool_id.as_str()]);

    for max_candidates in [3, 4] {
        let budget = Budget { split_parts: 2, max_hops: 1, max_candidates, max_expansions: 128 };
        let search_in = xone_routing::search_with_refinement_cutoff(
            &graph, &pools, endpoints, &total, budget, execution(), refinement,
        ).unwrap();
        assert_eq!(search_in.candidate_limit_dropped, 4 - max_candidates);
        let exact_in = xone_optimizer::optimize_with_refinement_cutoff(
            &pools, xone_optimizer::ExactInCandidates::from_search(&search_in), &total,
            &Amount::zero(), limits, optimization(), deadline,
        ).unwrap();
        assert_eq!(exact_in.single_route_baseline.unwrap().routes[0].path.edges[0].pool_id, pools[0].pool_id);
        assert_eq!(exact_in.allocation.gross_buy_amount, Amount(120u64.into()));
        assert_eq!(
            exact_in.allocation.routes.iter().map(|route| route.path.edges[0].pool_id.as_str()).collect::<BTreeSet<_>>(),
            best_pools,
        );

        let search_out = xone_routing::exact_out::search_with_refinement_cutoff(
            &graph, &pools, endpoints, (&total, &max_input), budget, execution(), refinement,
        ).unwrap();
        assert_eq!(search_out.candidate_limit_dropped, 4 - max_candidates);
        let exact_out = optimize_with_refinement_cutoff(
            &pools, &search_out.candidates, &total, &max_input, limits, optimization(), deadline,
        ).unwrap();
        assert_eq!(exact_out.single_route_baseline.unwrap().routes[0].edges[0].pool_id, pools[0].pool_id);
        assert_eq!(exact_out.allocation.required_input, Amount(74u64.into()));
        assert_eq!(
            exact_out.allocation.routes.iter().map(|route| route.edges[0].pool_id.as_str()).collect::<BTreeSet<_>>(),
            best_pools,
        );
    }
}

#[test]
fn retained_uneven_splits_improve_when_even_splits_do_not() {
    let template: Pool = serde_json::from_value(data()["grid"]["pools"][0].clone()).unwrap();
    let deep = with_even_reserves(&template, 1000);
    let mut shallow = with_reserves(&template, 54, 74);
    shallow.pool_id = format!("0x{:040x}", 0x4321);
    let pools = [deep, shallow];
    let graph = Graph::build(&pools).unwrap();
    let endpoints = (pools[0].token0.as_str(), pools[0].token1.as_str());
    let amount = |value: u64| Amount(value.into());
    let total = amount(100);
    let max_input = amount(250);
    let deadline = Instant::now() + Duration::from_secs(10);
    let refinement = xone_routing::SplitRefinement { cutoff: deadline, max_splits: 2 };
    let budget = Budget { split_parts: 2, max_hops: 1, max_candidates: 2, max_expansions: 128 };
    let execution = || SearchExecution { control: None, funds: None, max_pools_per_hop: None };
    let optimization = || OptimizationExecution { budget: None, funds: None };
    let limits = OptimizationLimits { parts: 1, max_splits: 2, max_evaluations: 2 };

    let search_in = xone_routing::search_with_refinement_cutoff(
        &graph, &pools, endpoints, &total, budget, execution(), refinement,
    ).unwrap();
    assert!(search_in.split_seed.iter().any(|(index, input)| {
        search_in.candidates[*index].edges[0].pool_id == pools[1].pool_id && *input == amount(25)
    }));
    let exact_in = xone_optimizer::optimize_with_refinement_cutoff(
        &pools, xone_optimizer::ExactInCandidates::from_search(&search_in), &total,
        &Amount::zero(), limits, optimization(), deadline,
    ).unwrap();
    assert_eq!(exact_in.single_route_baseline.unwrap().gross_buy_amount, amount(90));
    assert_eq!(exact_in.allocation.gross_buy_amount, amount(92));

    let search_out = xone_routing::exact_out::search_with_refinement_cutoff(
        &graph, &pools, endpoints, (&total, &max_input), budget, execution(), refinement,
    ).unwrap();
    assert!(search_out.candidates.iter().any(|candidate| {
        candidate.edges[0].pool_id == pools[1].pool_id && candidate.split_seed_output == Some(amount(13))
    }));
    let exact_out = optimize_with_refinement_cutoff(
        &pools, &search_out.candidates, &total, &max_input, limits, optimization(), deadline,
    ).unwrap();
    assert_eq!(exact_out.single_route_baseline.unwrap().required_input, amount(112));
    assert_eq!(exact_out.allocation.required_input, amount(108));
}

#[test]
fn retained_splits_compete_when_single_routes_would_fill_the_grid_budget() {
    let template: Pool = serde_json::from_value(data()["grid"]["pools"][0].clone()).unwrap();
    let pools = [0x1000, 0x2000, 0x3000].map(|id| {
        let mut pool = with_even_reserves(&template, 1000);
        pool.pool_id = format!("0x{id:040x}");
        pool
    });
    let graph = Graph::build(&pools).unwrap();
    let endpoints = (pools[0].token0.as_str(), pools[0].token1.as_str());
    let total = Amount(100u64.into());
    let max_input = Amount(200u64.into());
    let deadline = Instant::now() + Duration::from_secs(10);
    let refinement = xone_routing::SplitRefinement { cutoff: deadline, max_splits: 2 };
    let execution = || SearchExecution { control: None, funds: None, max_pools_per_hop: None };
    let optimization = || OptimizationExecution { budget: None, funds: None };

    for max_candidates in [2, 4] {
        let budget = Budget { split_parts: 2, max_hops: 1, max_candidates, max_expansions: 128 };
        let expected_candidates = pools.len().min(max_candidates);
        let expected_dropped = pools.len() - expected_candidates;
        let limits = OptimizationLimits {
            parts: 1,
            max_splits: 2,
            max_evaluations: expected_candidates,
        };

        let search_in = xone_routing::search_with_refinement_cutoff(
            &graph, &pools, endpoints, &total, budget, execution(), refinement,
        ).unwrap();
        assert_eq!(search_in.candidates.len(), expected_candidates);
        assert_eq!(search_in.candidate_limit_dropped, expected_dropped);
        assert_eq!(search_in.split_seed.len(), 2);
        let exact_in = xone_optimizer::optimize_with_refinement_cutoff(
            &pools, xone_optimizer::ExactInCandidates::from_search(&search_in), &total,
            &Amount::zero(), limits, optimization(), deadline,
        ).unwrap();
        assert_eq!(exact_in.evaluations, limits.max_evaluations);
        assert_eq!(exact_in.single_route_evaluations, limits.max_evaluations - 1);
        assert!(exact_in.selected_outside_grid && exact_in.budget_exhausted);
        assert!(!exact_in.grid_exhaustive);
        assert_eq!(exact_in.allocation.routes.len(), 2);
        assert_eq!(exact_in.allocation.sell_amount, total);
        assert_eq!(exact_in.allocation.refund, Amount::zero());
        assert!(exact_in.allocation.gross_buy_amount > exact_in.single_route_baseline.unwrap().gross_buy_amount);

        let search_out = xone_routing::exact_out::search_with_refinement_cutoff(
            &graph, &pools, endpoints, (&total, &max_input), budget, execution(), refinement,
        ).unwrap();
        assert_eq!(search_out.candidates.len(), expected_candidates);
        assert_eq!(search_out.candidate_limit_dropped, expected_dropped);
        assert_eq!(search_out.candidates.iter().filter(|route| route.split_seed_output.is_some()).count(), 2);
        let exact_out = optimize_with_refinement_cutoff(
            &pools, &search_out.candidates, &total, &max_input, limits, optimization(), deadline,
        ).unwrap();
        assert_eq!(exact_out.evaluations, limits.max_evaluations);
        assert_eq!(exact_out.single_route_evaluations, limits.max_evaluations - 1);
        assert!(exact_out.selected_outside_grid && exact_out.budget_exhausted);
        assert!(!exact_out.grid_exhaustive);
        assert_eq!(exact_out.allocation.routes.len(), 2);
        assert_eq!(exact_out.allocation.target_output, total);
        assert!(exact_out.allocation.required_input < exact_out.single_route_baseline.unwrap().required_input);
    }
}

#[test]
fn untruncated_split_gets_the_only_replay_when_whole_routes_are_over_budget() {
    let template: Pool = serde_json::from_value(data()["grid"]["pools"][0].clone()).unwrap();
    let first = with_even_reserves(&template, 1000);
    let mut second = first.clone();
    second.pool_id = format!("0x{:040x}", 0x2000);
    let pools = [first, second];
    let output = Amount(100u64.into());
    let max_input = Amount(106u64.into());
    let deadline = Instant::now() + Duration::from_secs(10);
    let search = xone_routing::exact_out::search_with_refinement_cutoff(
        &Graph::build(&pools).unwrap(),
        &pools,
        (&pools[0].token0, &pools[0].token1),
        (&output, &max_input),
        Budget {
            split_parts: 2,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 64,
        },
        SearchExecution { control: None, funds: None, max_pools_per_hop: None },
        xone_routing::SplitRefinement { cutoff: deadline, max_splits: 2 },
    )
    .unwrap();
    assert_eq!(search.candidate_limit_dropped, 0);
    assert_eq!(search.candidates.len(), 2);
    assert!(search.candidates.iter().all(|route| {
        route.split_seed_output == Some(Amount(50u64.into()))
    }));
    let result = optimize_with_refinement_cutoff(
        &pools,
        &search.candidates,
        &output,
        &max_input,
        OptimizationLimits { parts: 1, max_splits: 2, max_evaluations: 1 },
        OptimizationExecution { budget: None, funds: None },
        deadline,
    )
    .unwrap();
    assert!(result.ordered_execution_available && result.selected_outside_grid);
    assert_eq!(result.evaluations, 1);
    assert_eq!(result.single_route_evaluations, 0);
    assert_eq!(result.allocation.required_input, max_input);
    assert_eq!(result.allocation.target_output, output);
    assert_eq!(result.allocation.routes.len(), 2);
}

#[test]
fn retained_capacity_amounts_are_replayed_under_the_exact_out_budget() {
    let fixture = data();
    let template: Pool = serde_json::from_value(fixture["grid"]["pools"][0].clone()).unwrap();
    let first = with_even_reserves(&template, 100);
    let mut second = first.clone();
    second.pool_id = format!("0x{:040x}", 0x2000);
    let pools = [first, second];
    let state = pools.iter().map(|pool| (pool.pool_id.clone(), pool.clone())).collect();
    let snapshot = xone_routing::exact_out::ExactOutSnapshot::new(&state, None).unwrap();
    let amount = |units: u32| Amount(units.into());
    let mut cap = Amount::zero();
    let paths = pools.iter().zip([60, 40]).map(|(pool, target)| {
        let edge = Edge {
            pool_id: pool.pool_id.clone(),
            protocol: pool.protocol.clone(),
            from_token: None,
            to: pool.token1.clone(),
            zero_for_one: true,
            orca_two_hop: false,
        };
        let required = snapshot.quote(std::slice::from_ref(&edge), &amount(target)).unwrap().amount_in;
        cap = Amount::checked(&cap.0 + &required.0).unwrap();
        let mut path = snapshot.quote(&[edge], &amount(80)).unwrap();
        path.split_seed_output = Some(amount(target));
        path
    }).collect::<Vec<_>>();
    assert!(paths.iter().all(|path| path.amount_in > cap));
    let limits = OptimizationLimits { parts: 1, max_splits: 2, max_evaluations: 2 };
    let result = optimize_with_refinement_cutoff(
        &pools, &paths, &amount(100), &cap, limits,
        OptimizationExecution { budget: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    ).unwrap();
    assert!(result.selected_outside_grid);
    assert_eq!(result.allocation.required_input, cap);
    assert_eq!(result.evaluations, limits.max_evaluations);
    assert_eq!(
        result.allocation.routes.iter().map(|route| route.output_target().clone()).collect::<Vec<_>>(),
        vec![amount(60), amount(40)],
    );
    assert!(result.allocation.routes.iter().all(|route| route.split_seed_output.is_none()));
}

#[test]
fn over_budget_grid_splits_seed_affordable_integer_refinement() {
    let fixture = data();
    let grid = &fixture["grid"];
    let reference: Vec<Pool> = serde_json::from_value(grid["pools"].clone()).unwrap();
    let route = &grid["paths"][1];
    let edges = path_edges(&reference, route);
    let first = reference.iter().find(|pool| pool.pool_id == edges[0].pool_id).unwrap();
    let last = reference.iter().find(|pool| pool.pool_id == edges[1].pool_id).unwrap();
    let mut alternate = with_even_reserves(first, 2_000);
    alternate.pool_id = format!("0x{:040x}", 0x2000);
    let pools = [with_even_reserves(first, 1_000), alternate, with_even_reserves(last, 90_000)];
    let output = "903".parse().unwrap();
    let cap = "1340".parse().unwrap();
    let funds = Funds {
        sender: grid["context"]["sender"].as_str().unwrap(),
        recipient: grid["context"]["recipient"].as_str().unwrap(),
    };
    let paths = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        route[0].as_str().unwrap(),
        route[2].as_str().unwrap(),
        &output,
        Budget { split_parts: 2, max_hops: 2, max_candidates: 8, max_expansions: 64 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: Some(funds) },
    ).unwrap().candidates;
    assert_eq!(paths.len(), 2);
    let limits = OptimizationLimits { parts: 2, max_splits: 2, max_evaluations: 48 };
    assert_eq!(
        optimize(&pools, &paths, &output, &cap, limits, funds, None).unwrap_err().0,
        "EXACT_OUT_MAX_INPUT"
    );
    let result = optimize_with_refinement_cutoff(
        &pools, &paths, &output, &cap, limits,
        OptimizationExecution { budget: None, funds: Some(funds) },
        Instant::now() + Duration::from_secs(10),
    ).unwrap();
    assert!(result.selected_outside_grid);
    assert_eq!(result.allocation.routes.len(), 2);
    assert_eq!(result.allocation.target_output, output);
    assert_eq!(result.allocation.input_budget, cap);
    assert!(result.allocation.required_input <= cap);
    assert!(result.evaluations <= limits.max_evaluations);
}

#[test]
fn ordered_grid_allocations_match_original_router_transactions_and_all_pair_ledgers() {
    let f = data();
    let g = &f["grid"];
    let pools: Vec<Pool> = serde_json::from_value(g["pools"].clone()).unwrap();
    let target: Amount = g["target_output"].as_str().unwrap().parse().unwrap();
    let max: Amount = g["max_input"].as_str().unwrap().parse().unwrap();
    let funds = Funds {
        sender: g["context"]["sender"].as_str().unwrap(),
        recipient: g["context"]["recipient"].as_str().unwrap(),
    };
    let (mut successful, mut failed) = (0, 0);
    for p in g["plans"].as_array().unwrap() {
        let proposals = p["proposal"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| ExactOutProposal {
                edges: path_edges(
                    &pools,
                    &g["paths"][step["path_index"].as_u64().unwrap() as usize],
                ),
                amount_out: step["amount_out"].as_str().unwrap().parse().unwrap(),
            })
            .collect::<Vec<_>>();
        let allocation = evaluate_allocation(&pools, &proposals, &target, &max, funds);
        if p["feasible"] == false {
            assert!(allocation.is_err(), "plan {}", p["id"]);
            failed += 1;
            continue;
        }
        let a = allocation.unwrap_or_else(|e| panic!("plan {}: {e}", p["id"]));
        assert_eq!(
            a.required_input.to_string(),
            p["required_input"].as_str().unwrap()
        );
        assert_eq!(a.target_output, target);
        let mut state = pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect::<BTreeMap<_, _>>();
        for route in &a.routes {
            let q = xone_routing::exact_out::evaluate_path(
                &mut state,
                &route.edges,
                &route.amount_out,
                funds,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(q).unwrap(),
                serde_json::to_value(route).unwrap()
            );
        }
        let expected: Vec<Pool> = serde_json::from_value(p["expected_pools"].clone()).unwrap();
        assert_eq!(
            state,
            expected
                .into_iter()
                .map(|p| (p.pool_id.clone(), p))
                .collect(),
            "plan {}",
            p["id"]
        );
        successful += 1;
    }
    assert_eq!(successful + failed, 39);
    assert!(successful > 0 && failed > 0);
}

#[test]
fn exact_out_compares_larger_shared_pool_splits_within_the_work_budget() {
    let fixture = data();
    let grid = &fixture["grid"];
    let reference: Vec<Pool> = serde_json::from_value(grid["pools"].clone()).unwrap();
    let edges = path_edges(&reference, &grid["paths"][1]);
    let first = reference
        .iter()
        .find(|pool| pool.pool_id == edges[0].pool_id)
        .unwrap();
    let last = reference
        .iter()
        .find(|pool| pool.pool_id == edges[1].pool_id)
        .unwrap();
    let mut pools = (1..=6)
        .map(|index| {
            let mut pool = with_even_reserves(first, 1_000);
            pool.pool_id = format!("0x{:040x}", 0x1000 + index);
            pool
        })
        .collect::<Vec<_>>();
    pools.push(with_even_reserves(last, 90_000));
    let target: Amount = "903".parse().unwrap();
    let max_input: Amount = "1000000".parse().unwrap();
    let funds = Funds {
        sender: grid["context"]["sender"].as_str().unwrap(),
        recipient: grid["context"]["recipient"].as_str().unwrap(),
    };
    let tokens = grid["paths"][1].as_array().unwrap();
    let paths = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        tokens[0].as_str().unwrap(),
        tokens[2].as_str().unwrap(),
        &target,
        Budget {
            split_parts: 16,
            max_hops: 2,
            max_candidates: 16,
            max_expansions: 1_000,
        },
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: Some(funds),
        },
    )
    .unwrap()
    .candidates;
    assert_eq!(paths.len(), 6);
    let limits = OptimizationLimits {
        parts: 16,
        max_splits: 6,
        max_evaluations: 300,
    };
    let pair = optimize(
        &pools,
        &paths,
        &target,
        &max_input,
        OptimizationLimits {
            max_splits: 2,
            ..limits
        },
        funds,
        None,
    )
    .unwrap();
    let mut scored = BTreeSet::new();
    let result = optimize_with_costs(
        &pools,
        &paths,
        &target,
        &max_input,
        limits,
        OptimizationExecution {
            budget: None,
            funds: Some(funds),
        },
        &mut |allocation| {
            assert_eq!(allocation.target_output, target);
            let key = allocation
                .routes
                .iter()
                .map(|route| {
                    (
                        route.edges[0].pool_id.clone(),
                        route.output_target().clone(),
                    )
                })
                .collect::<Vec<_>>();
            assert!(scored.insert(key));
            Ok(Some(Amount::zero()))
        },
    )
    .unwrap();
    assert!(result.optimization.budget_exhausted && !result.optimization.grid_exhaustive);
    assert_eq!(result.optimization.evaluations, limits.max_evaluations);
    assert_eq!(result.ranking.evaluated_candidates, scored.len());
    let winner = result.optimization.allocation;
    assert!(winner.routes.len() > 2);
    assert!(winner.required_input < pair.allocation.required_input);
    let proposals = winner
        .routes
        .iter()
        .map(|route| ExactOutProposal {
            edges: route.edges.clone(),
            amount_out: route.output_target().clone(),
        })
        .collect::<Vec<_>>();
    let replay = evaluate_allocation(&pools, &proposals, &target, &max_input, funds).unwrap();
    assert_eq!(replay.required_input, winner.required_input);
    assert_eq!(replay.gross_output(), &target);

    // Equal atomic boundaries are a single proposal even when the configured
    // grid has more parts than the available output atoms.
    let tiny: Amount = "3".parse().unwrap();
    let tiny_result = optimize_with_costs(
        &pools,
        &paths,
        &tiny,
        &max_input,
        OptimizationLimits {
            max_splits: 2,
            ..limits
        },
        OptimizationExecution {
            budget: None,
            funds: Some(funds),
        },
        &mut |_| Ok(Some(Amount::zero())),
    )
    .unwrap();
    assert!(tiny_result.optimization.grid_exhaustive);
    assert_eq!(tiny_result.ranking.evaluated_candidates, 6 + 2 * 6 * 5);
}
#[test]
fn exact_out_shared_first_hop_rounding_proves_the_winning_input_before_grid_search() {
    let g = &data()["grid"];
    let pools: Vec<Pool> = serde_json::from_value(g["pools"].clone()).unwrap();
    let target: Amount = "9000".parse().unwrap();
    let funds = Funds {
        sender: g["context"]["sender"].as_str().unwrap(),
        recipient: g["context"]["recipient"].as_str().unwrap(),
    };
    let search = xone_routing::exact_out::search(
        &Graph::build(&pools).unwrap(),
        &pools,
        g["paths"][0][0].as_str().unwrap(),
        g["paths"][0][1].as_str().unwrap(),
        &target,
        Budget {
            split_parts: 16,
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
    assert_eq!(search.candidates.len(), 3);
    let result = optimize_with_refinement_cutoff(
        &pools,
        &search.candidates,
        &target,
        &"20000".parse().unwrap(),
        OptimizationLimits {
            parts: 16,
            max_splits: 3,
            max_evaluations: 64,
        },
        OptimizationExecution {
            budget: None,
            funds: Some(funds),
        },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.allocation.required_input.to_string(), "3785");
    assert_eq!(result.allocation.gross_output(), &target);
    assert_eq!(result.allocation.routes.len(), 1);
    assert!(!result.budget_exhausted && !result.grid_exhaustive);
    assert!(result.evaluations < 64);
    let proof = serde_json::to_value(result.attained_amount_bound.unwrap()).unwrap();
    assert_eq!(proof["limitAtoms"], "3785");
    assert_eq!(proof["gapAtoms"], "0");
}

#[test]
fn first_hop_bound_respects_other_pools_with_equal_rates_and_rejects_underquotes() {
    use xone_optimizer::constant_product_bound::{evaluate, Objective, BOUND_MISMATCH};
    let g = &data()["grid"];
    let mut pools: Vec<Pool> = serde_json::from_value(g["pools"].clone()).unwrap();
    // Both paths have slope 2.4 * 0.997^2. Three atoms on the first
    // pool produce just one intermediate atom, while the direct path
    // can deliver all seven target atoms for the same input.
    pools[0] = with_reserves(&pools[0], 1_000_000, 600_000);
    pools[1] = with_reserves(&pools[1], 1_000_000, 4_000_000);
    pools[3] = with_reserves(&pools[3], 1_000_000, 2_392_800);
    let two = path_edges(&pools, &g["paths"][1]);
    let direct = path_edges(&pools, &g["paths"][0]);
    let check = |paths: [&[Edge]; 2], input: u32| {
        evaluate(
            &pools,
            paths,
            Objective::ExactOut {
                output: &Amount(7u32.into()),
                selected_input: &Amount(input.into()),
            },
        )
    };
    for paths in [
        [two.as_slice(), direct.as_slice()],
        [direct.as_slice(), two.as_slice()],
    ] {
        let proof = serde_json::to_value(check(paths, 4).unwrap().unwrap()).unwrap();
        assert_eq!(proof["limitAtoms"], "3");
        assert_eq!(proof["gapAtoms"], "1");
    }
    let repeated = [two.as_slice(), two.as_slice()];
    assert_eq!(check(repeated, 3).unwrap_err().0, BOUND_MISMATCH);
    let proof = serde_json::to_value(check(repeated, 4).unwrap().unwrap()).unwrap();
    assert_eq!(proof["limitAtoms"], "4");
}

#[test]
fn exact_out_solver_matches_exhaustive_original_grid_and_preserves_a_bounded_fallback() {
    let f = data();
    let g = &f["grid"];
    let pools: Vec<Pool> = serde_json::from_value(g["pools"].clone()).unwrap();
    let target: Amount = g["target_output"].as_str().unwrap().parse().unwrap();
    let max: Amount = g["max_input"].as_str().unwrap().parse().unwrap();
    let funds = Funds {
        sender: g["context"]["sender"].as_str().unwrap(),
        recipient: g["context"]["recipient"].as_str().unwrap(),
    };
    let graph = Graph::build(&pools).unwrap();
    let sell = f["identities"]["token0"]["address"].as_str().unwrap();
    let buy = f["identities"]["token2"]["address"].as_str().unwrap();
    let search = xone_routing::exact_out::search(
        &graph,
        &pools,
        sell,
        buy,
        &target,
        Budget {
            split_parts: 4,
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
    assert_eq!(search.candidates.len(), 3);
    let limits = OptimizationLimits {
        parts: 4,
        max_splits: 3,
        max_evaluations: 10000,
    };
    let result = optimize(
        &pools,
        &search.candidates,
        &target,
        &max,
        limits,
        funds,
        None,
    )
    .unwrap();
    assert_eq!(
        result.allocation.required_input.to_string(),
        g["best_required_input"].as_str().unwrap()
    );
    assert_eq!(result.allocation.target_output, target);
    assert!(result.grid_exhaustive);
    assert!(!result.budget_exhausted);
    // The capacity probe on the shallow path supplies an additional integer
    // split. It must not displace any original on-chain grid replay.
    let original_plans = g["plans"].as_array().unwrap().len();
    assert_eq!(original_plans, 39);
    assert_eq!(result.off_grid_evaluations, 1);
    assert_eq!(result.evaluations, original_plans + result.off_grid_evaluations);
    assert!(result.allocation.routes.len() > 1);
    let bounded = optimize(
        &pools,
        &search.candidates,
        &target,
        &max,
        OptimizationLimits {
            max_evaluations: 1,
            ..limits
        },
        funds,
        None,
    )
    .unwrap();
    assert_eq!(bounded.allocation.routes.len(), 1);
    assert_eq!(bounded.allocation.target_output, target);
    assert!(bounded.budget_exhausted);
    assert!(!bounded.grid_exhaustive);
    let too_small = Amount::checked(&result.allocation.required_input.0 - 1u8).unwrap();
    assert_eq!(
        optimize(
            &pools,
            &search.candidates,
            &target,
            &too_small,
            limits,
            funds,
            None
        )
        .unwrap_err()
        .0,
        "EXACT_OUT_MAX_INPUT"
    );
    let cancel = AtomicBool::new(true);
    assert_eq!(
        optimize(
            &pools,
            &search.candidates,
            &target,
            &max,
            limits,
            funds,
            Some((&cancel, Instant::now() + Duration::from_secs(1)))
        )
        .unwrap_err()
        .0,
        "BUDGET_EXHAUSTED"
    );
}

#[test]
fn independent_exact_out_grid_matches_original_router_for_disjoint_paths() {
    let f = data();
    let g = &f["grid"];
    let pools: Vec<Pool> = serde_json::from_value(g["pools"].clone()).unwrap();
    let target: Amount = g["target_output"].as_str().unwrap().parse().unwrap();
    let max: Amount = g["max_input"].as_str().unwrap().parse().unwrap();
    let funds = Funds {
        sender: g["context"]["sender"].as_str().unwrap(),
        recipient: g["context"]["recipient"].as_str().unwrap(),
    };
    let state: BTreeMap<_, _> = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let paths = [0usize, 1].map(|index| {
        xone_routing::exact_out::evaluate_path(
            &mut state.clone(),
            &path_edges(&pools, &g["paths"][index]),
            &target,
            funds,
        )
        .unwrap()
    });
    let expected = g["plans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|plan| {
            plan["feasible"] == true
                && plan["proposal"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|step| step["path_index"].as_u64().unwrap() < 2)
        })
        .map(|plan| {
            plan["required_input"]
                .as_str()
                .unwrap()
                .parse::<Amount>()
                .unwrap()
        })
        .min()
        .unwrap();
    let result = optimize(
        &pools,
        &paths,
        &target,
        &max,
        OptimizationLimits {
            parts: 4,
            max_splits: 2,
            max_evaluations: 32,
        },
        funds,
        None,
    )
    .unwrap();
    assert!(result.used_independent_grid && result.grid_exhaustive);
    assert_eq!(result.allocation.required_input, expected);
    assert_eq!(result.allocation.gross_output(), &target);
    assert_eq!(result.allocation.routes.len(), 2);
    assert_eq!(
        result.single_route_baseline.unwrap().required_input,
        paths[0].amount_in
    );

    let cutoff = Instant::now();
    let cancelled = AtomicBool::new(false);
    let bounded = |deadline| {
        optimize_with_refinement_cutoff(
            &pools,
            &paths,
            &target,
            &max,
            OptimizationLimits {
                parts: 4,
                max_splits: 2,
                max_evaluations: 32,
            },
            OptimizationExecution {
                budget: Some((&cancelled, deadline)),
                funds: Some(funds),
            },
            cutoff,
        )
    };
    let early = bounded(cutoff + Duration::from_secs(10)).unwrap();
    assert!(early.refinement_deadline_hit && early.budget_exhausted && !early.grid_exhaustive);
    assert_eq!(early.allocation.gross_output(), &target);
    assert_eq!(early.allocation.required_input, paths[0].amount_in);
    assert_eq!(bounded(cutoff).unwrap_err().0, "BUDGET_EXHAUSTED");
}

#[test]
fn capacity_seed_truncation_keeps_exact_out_grid_allocation() {
    use std::time::{Duration, Instant};
    use xone_domain::Amount;
    use xone_routing::exact_out::evaluate_path;
    let template: Pool = serde_json::from_value(data()["cases"][0]["pools"][0].clone()).unwrap();
    let mut pools = Vec::new();
    for i in 0..129u32 {
        let mut p = template.clone();
        p.pool_id = format!("0x{:040x}", 0x1000 + i);
        p.reserve0 = Amount(1_000_000u32.into());
        p.reserve1 = Amount(120u32.into());
        let reserve0 = p.reserve0.clone();
        let reserve1 = p.reserve1.clone();
        let swap = p.v2.as_mut().unwrap().swap.as_mut().unwrap();
        swap.raw_balance0 = reserve0;
        swap.raw_balance1 = reserve1;
        pools.push(p);
    }
    let sell = pools[0].token0.clone();
    let graph = Graph::build(&pools).unwrap();
    let funds = Funds { sender: "0x000000000000000000000000000000000000dead", recipient: "0x000000000000000000000000000000000000beef" };
    let output = Amount(100u32.into());
    let max_input = Amount(1_500_000u32.into());
    let probe_output = Amount(10u32.into());
    let mut quotes = Vec::new();
    for edge in graph.adjacency[&sell].iter() {
        let mut state = pools.iter().map(|p| (p.pool_id.clone(), p.clone())).collect();
        let quote = evaluate_path(&mut state, std::slice::from_ref(edge), &probe_output, funds).unwrap();
        quotes.push(quote);
    }
    assert_eq!(quotes.len(), 129);
    let result = optimize_with_refinement_cutoff(
        &pools, &quotes, &output, &max_input,
        OptimizationLimits { parts: 100, max_splits: 2, max_evaluations: 1000 },
        OptimizationExecution { budget: None, funds: Some(funds) }, Instant::now() + Duration::from_secs(10),
    ).unwrap();
    assert_eq!(result.allocation.routes.len(), 2);
    assert_eq!(result.allocation.required_input, Amount(1_432_872u32.into()));
    assert_eq!(result.allocation.routes[0].edges[0].pool_id, pools[0].pool_id);
    assert_eq!(result.allocation.routes[1].edges[0].pool_id, pools[1].pool_id);
    assert_eq!(result.allocation.routes[0].output_target(), &Amount(50u32.into()));
    assert_eq!(result.allocation.routes[1].output_target(), &Amount(50u32.into()));
    assert_eq!(result.allocation.routes[0].amount_in, Amount(716_436u32.into()));
    assert_eq!(result.allocation.routes[1].amount_in, Amount(716_436u32.into()));
    assert_eq!(result.evaluations, 1_000);
    assert!(result.allocation_limit_hit);
    assert!(result.budget_exhausted);
}
