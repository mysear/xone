use xone_domain::*;
use xone_execution_plan::*;
use xone_optimizer::*;
use xone_routing::*;

#[test]
fn curve_ng_binding_replays_output_and_preserves_a_positive_minimum() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/curve-ng-service-state.json"))
            .unwrap();
    let case = &fixture["cases"][0];
    let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let ng = pool.multi_asset.as_ref().unwrap().curve_ng.as_ref().unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.hash = ng.block_hash.clone();
    snapshot.reference.block.number_or_slot = ng.block_number;
    snapshot.reference.block.timestamp_ms = ng.timestamp * 1000;
    snapshot.reference.adapter_set_hash = hash(&[&pool.adapter_version]).unwrap();
    snapshot.pools = vec![pool];
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let pool = &snapshot.pools[0];
    let context = Context {
        chain_key: pool.chain_key.clone(),
        caller: format!("0x{:040x}", 1),
        recipient: format!("0x{:040x}", 2),
        sell_token: pool.token0.clone(),
        buy_token: pool.token1.clone(),
        slippage_bps: 10000,
        deadline_ms: snapshot.reference.block.timestamp_ms + 10_000,
    };
    let amount = case["original"]["input"].as_str().unwrap().parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &context.sell_token,
        &context.buy_token,
        &amount,
        Budget {
            split_parts: 1,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 16,
        },
    )
    .unwrap();
    let mut allocation =
        optimize(&snapshot.pools, &paths.candidates, &amount, 1, 1, &Amount::zero()).unwrap();
    let executor = format!("0x{:040x}", 3);
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let bound = curve_ng::bind(&plan, &snapshot.pools, &executor).unwrap();
    assert_eq!(bound.minimum_received.to_string(), "1");

    let claimed = Amount::checked(&allocation.gross_buy_amount.0 + 1u8).unwrap();
    allocation.gross_buy_amount = claimed.clone();
    allocation.net_buy_amount = claimed.clone();
    allocation.routes[0].amount_out = claimed.clone();
    allocation.routes[0].path.amount_out = claimed;
    let forged = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    assert_eq!(
        curve_ng::bind(&forged, &snapshot.pools, &executor)
            .err()
            .unwrap()
            .0,
        "EXECUTION_ALLOCATION_MISMATCH"
    );
}

#[test]
fn singleton_plans_commit_executable_signed_delta_limits() {
    use xone_optimizer::exact_out::ExactOutAllocation;
    use xone_routing::exact_out::ExactOutPathQuote;

    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let address = |n: u8| format!("0x{n:040x}");
    let context = Context {
        chain_key: snapshot.reference.block.chain_key.clone(),
        caller: address(1),
        recipient: address(2),
        sell_token: address(3),
        buy_token: address(4),
        slippage_bps: 100,
        deadline_ms: 2000,
    };
    let cap = Amount::checked((i128::MAX as u128).into()).unwrap();
    let budget = Amount::checked(u128::MAX.into()).unwrap();
    let output: Amount = "1".parse().unwrap();
    let manager = address(5);
    for protocol in [
        "uniswap-v4-advanced",
        v4_single::INFINITY_CL,
        v4_single::INFINITY_BIN,
    ] {
        let allocation = ExactOutAllocation {
            required_input: cap.clone(),
            target_output: output.clone(),
            gross_buy_amount: None,
            input_budget: budget.clone(),
            unused_input_budget: Amount::checked(&budget.0 - &cap.0).unwrap(),
            routes: vec![ExactOutPathQuote {
                amount_units: Vec::new(),
                tokens: vec![context.sell_token.clone(), context.buy_token.clone()],
                edges: vec![Edge {
                    pool_id: format!("{manager}/0x{:064x}", 1),
                    protocol: protocol.into(),
                    to: context.buy_token.clone(),
                    from_token: None,
                    zero_for_one: true,
                    orca_two_hop: false,
                }],
                amounts: vec![cap.clone(), output.clone()],
                amount_in: cap.clone(),
                amount_out: output.clone(),
                target_output: None,
                split_seed_output: None,
                intermediate_surplus: Default::default(),
                intermediate_transfer_fees: Default::default(),
                factory: manager.clone(),
            }],
        };
        let plan = xone_execution_plan::exact_out::build(
            &context,
            &allocation,
            &snapshot.reference,
            "policy",
        )
        .unwrap();
        assert_eq!(plan.max_sell_amount, cap);
        xone_execution_plan::exact_out::verify(&plan).unwrap();

        let route = &allocation.routes[0];
        let mut exact_in = Allocation {
            sell_amount: cap.clone(),
            gross_buy_amount: output.clone(),
            net_buy_amount: output.clone(),
            refund: Amount::zero(),
            route_amounts: vec![],
            routes: vec![AllocatedRoute {
                path: PathQuote {
                    edges: route.edges.clone(),
                    tokens: route.tokens.clone(),
                    amount_in: cap.clone(),
                    amount_out: output.clone(),
                },
                amount_in: cap.clone(),
                amount_out: output.clone(),
            }],
        };
        let plan = build(&context, &exact_in, &snapshot.reference, "policy").unwrap();
        assert_eq!(plan.min_buy_amount, output);
        verify_plan_hash(&plan).unwrap();

        exact_in.sell_amount = Amount::checked(&cap.0 + 1u8).unwrap();
        exact_in.routes[0].amount_in = exact_in.sell_amount.clone();
        exact_in.routes[0].path.amount_in = exact_in.sell_amount.clone();
        assert_eq!(
            build(&context, &exact_in, &snapshot.reference, "policy")
                .unwrap_err()
                .0,
            "V4_SINGLE_AMOUNT_RANGE"
        );
    }
}

#[test]
fn economic_hash_includes_recipient_and_slippage() {
    let s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&s.pools).unwrap(),
        &s.pools,
        "A",
        "B",
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 100,
        },
    )
    .unwrap();
    let allocation =
        optimize(&s.pools, &paths.candidates, &amount, 20, 1, &Amount::zero()).unwrap();
    let context = Context {
        chain_key: "evm:31337".into(),
        caller: "caller".into(),
        recipient: "alice".into(),
        sell_token: "A".into(),
        buy_token: "B".into(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let a = build(&context, &allocation, &s.reference, "policy").unwrap();
    let mut changed = context.clone();
    changed.recipient = "bob".into();
    let b = build(&changed, &allocation, &s.reference, "policy").unwrap();
    assert_ne!(a.plan_hash, b.plan_hash);
    assert!(evm_transaction(&a, "0x0000000000000000000000000000000000000001", &[]).is_err());

    let mut malformed = allocation.clone();
    let mut empty_route = allocation.routes[0].clone();
    empty_route.amount_in = Amount::zero();
    empty_route.amount_out = Amount::zero();
    empty_route.path.amount_in = Amount::zero();
    empty_route.path.amount_out = Amount::zero();
    malformed.routes.push(empty_route);
    assert_eq!(
        build(&context, &malformed, &s.reference, "policy").unwrap_err().0,
        "EXACT_IN_INVALID_ALLOCATION"
    );

    let target = "0x0000000000000000000000000000000000000001";
    let mut context = context;
    context.caller = target.into();
    context.recipient = target.into();
    let mut refundable = allocation;
    refundable.refund = "1".parse().unwrap();
    let plan = build(&context, &refundable, &s.reference, "policy").unwrap();
    assert_eq!(
        evm_transaction(&plan, target, &[target.into()])
            .unwrap_err()
            .0,
        "EXECUTION_ADAPTER_UNSUPPORTED"
    );
}

#[test]
fn v3_quote_cannot_be_encoded_as_v2_router_calldata() {
    let p: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        evm_transaction(&plan, target, &[target.into()])
            .unwrap_err()
            .0,
        "EXECUTION_ADAPTER_UNSUPPORTED"
    );
}

#[test]
fn singleton_quotes_cannot_be_encoded_as_v2_router_calldata() {
    let f: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/singleton-state.json")).unwrap();
    let pools: Vec<Pool> = serde_json::from_value(f["pools"].clone()).unwrap();
    for p in pools {
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        snapshot.pools = vec![p.clone()];
        snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
        let amount = "10000".parse().unwrap();
        let paths = search(
            &Graph::build(&snapshot.pools).unwrap(),
            &snapshot.pools,
            &p.token0,
            &p.token1,
            &amount,
            Budget {
                split_parts: 20,
                max_hops: 1,
                max_candidates: 4,
                max_expansions: 10,
            },
        )
        .unwrap();
        let allocation = optimize(
            &snapshot.pools,
            &paths.candidates,
            &amount,
            20,
            1,
            &Amount::zero(),
        )
        .unwrap();
        let context = Context {
            chain_key: p.chain_key.clone(),
            caller: p.token0.clone(),
            recipient: p.token1.clone(),
            sell_token: p.token0.clone(),
            buy_token: p.token1.clone(),
            slippage_bps: 50,
            deadline_ms: 2000,
        };
        let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
        let target = "0x0000000000000000000000000000000000000001";
        assert_eq!(
            evm_transaction(&plan, target, &[target.into()])
                .unwrap_err()
                .0,
            "EXECUTION_ADAPTER_UNSUPPORTED"
        );
    }
}

#[test]
fn raydium_quote_cannot_be_encoded_as_evm_v2_calldata() {
    let p: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/raydium-state.json")).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.block.chain_key = p.chain_key.clone();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert!(evm_transaction(&plan, target, &[target.into()]).is_err());
}

#[test]
fn orca_quote_cannot_be_encoded_as_evm_v2_calldata() {
    let p: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/orca-state.json")).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.block.chain_key = p.chain_key.clone();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert!(evm_transaction(&plan, target, &[target.into()]).is_err());
}

#[test]
fn rayclmm_quote_cannot_be_encoded_as_evm_v2_calldata() {
    let p: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/rayclmm-state.json")).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.block.chain_key = p.chain_key.clone();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert!(evm_transaction(&plan, target, &[target.into()]).is_err());
}

#[test]
fn rayclmm_token_fee_quote_cannot_be_encoded_as_evm_v2_calldata() {
    let mut p: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/rayclmm-state.json")).unwrap();
    p.protocol = "raydium-clmm-token-fee".into();
    p.adapter_version = "raydium-clmm/6d7a0f82-spl-token-fee-1".into();
    p.raydium_clmm.as_mut().unwrap().collect_fee_on = 1;
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.block.chain_key = p.chain_key.clone();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert!(evm_transaction(&plan, target, &[target.into()]).is_err());
}

#[test]
fn rayclmm_bitmap_quote_cannot_be_encoded_as_evm_v2_calldata() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/rayclmm-bitmap-quotes.json"
    ))
    .unwrap();
    let p: Pool = serde_json::from_value(fixture["base_pool"].clone()).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.block.chain_key = p.chain_key.clone();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert!(evm_transaction(&plan, target, &[target.into()]).is_err());
}

#[test]
fn rayclmm_seed_quote_cannot_be_encoded_as_evm_v2_calldata() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/rayclmm-seed-quotes.json"
    ))
    .unwrap();
    let p: Pool = serde_json::from_value(fixture["base_pool"].clone()).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.block.chain_key = p.chain_key.clone();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert!(evm_transaction(&plan, target, &[target.into()]).is_err());
}

#[test]
fn rayclmm_dynamic_quote_cannot_be_encoded_as_evm_v2_calldata() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/rayclmm-dynamic-quotes.json"
    ))
    .unwrap();
    let p: Pool = serde_json::from_value(fixture["base_pool"].clone()).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.block.chain_key = p.chain_key.clone();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "10000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert!(evm_transaction(&plan, target, &[target.into()]).is_err());
}

#[test]
fn weighted_quote_cannot_be_encoded_as_v2_router_calldata() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/weighted-state.json")).unwrap();
    let p: Pool = serde_json::from_value(fixture["pools"][0].clone()).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "1000000000000000000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        evm_transaction(&plan, target, &[target.into()])
            .unwrap_err()
            .0,
        "EXECUTION_ADAPTER_UNSUPPORTED"
    );
}

#[test]
fn weighted_static_quote_cannot_be_encoded_as_v2_router_calldata() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/weighted-static-state.json"
    ))
    .unwrap();
    let p: Pool = serde_json::from_value(fixture["pools"][0].clone()).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools = vec![p.clone()];
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let amount = "1000000000000000000".parse().unwrap();
    let paths = search(
        &Graph::build(&snapshot.pools).unwrap(),
        &snapshot.pools,
        &p.token0,
        &p.token1,
        &amount,
        Budget {
            split_parts: 20,
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 10,
        },
    )
    .unwrap();
    let allocation = optimize(
        &snapshot.pools,
        &paths.candidates,
        &amount,
        20,
        1,
        &Amount::zero(),
    )
    .unwrap();
    let context = Context {
        chain_key: p.chain_key.clone(),
        caller: p.token0.clone(),
        recipient: p.token1.clone(),
        sell_token: p.token0.clone(),
        buy_token: p.token1.clone(),
        slippage_bps: 50,
        deadline_ms: 2000,
    };
    let plan = build(&context, &allocation, &snapshot.reference, "policy").unwrap();
    let target = "0x0000000000000000000000000000000000000001";
    assert_eq!(
        evm_transaction(&plan, target, &[target.into()])
            .unwrap_err()
            .0,
        "EXECUTION_ADAPTER_UNSUPPORTED"
    );
}
