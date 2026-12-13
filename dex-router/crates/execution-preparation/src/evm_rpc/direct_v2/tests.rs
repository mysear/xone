use super::*;

#[test]
fn base_token_versions_are_required_independently_of_receipt_layouts() {
    assert!(admitted_runtime(8453, BASE_USDC, BASE_USDC_SHA));
    assert!(admitted_runtime(8453, BASE_WETH, BASE_WETH_SHA));
    let other = "a".repeat(64);
    assert!(!admitted_runtime(8453, BASE_USDC, &other));
    assert!(!admitted_runtime(8453, BASE_WETH, &other));
    assert!(!admitted_runtime(8453, IMPLEMENTATION, BASE_USDC_SHA));
    for chain in [10, 56] {
        assert!(!admitted_runtime(chain, BASE_USDC, BASE_USDC_SHA));
        assert!(admitted_runtime(chain, BASE_WETH, &other));
    }
    let word = format!("0x{:0>64}", &IMPLEMENTATION[2..]);
    address_result(&json!(word), IMPLEMENTATION).unwrap();
    for invalid in [
        IMPLEMENTATION.to_owned(),
        format!("0x01{}", &word[4..]),
        format!("{word}00"),
        format!("0x{:0>64}", &BASE_USDC[2..]),
    ] {
        assert!(address_result(&json!(invalid), IMPLEMENTATION).is_err());
    }
}

fn amount(n: u64) -> Amount {
    Amount(n.into())
}

fn initial() -> (evm::Preparation, FeeContext) {
    let fees = FeeContext {
        chain_id: 8453,
        nonce: 2,
        gas_limit: 50_000,
        max_fee_per_gas: amount(2),
        max_priority_fee_per_gas: amount(1),
        max_network_fee: amount(100_150),
    };
    let tx = evm::Eip1559Transaction {
        chain_id: fees.chain_id,
        nonce: fees.nonce,
        gas_limit: fees.gas_limit,
        max_fee_per_gas: fees.max_fee_per_gas.clone(),
        max_priority_fee_per_gas: fees.max_priority_fee_per_gas.clone(),
        from: format!("0x{}", "11".repeat(20)),
        to: format!("0x{}", "22".repeat(20)),
        value: Amount::zero(),
        data: "0x01020304".into(),
    };
    let component = evm::Preparation {
        schema_version: 1,
        plan_hash: "a".repeat(64),
        binding_hash: "b".repeat(64),
        snapshot_hash: "c".repeat(64),
        funding_observation_hash: "d".repeat(64),
        ready: true,
        blockers: vec![],
        required_input: amount(10),
        max_network_fee: amount(100_000),
        intrinsic_gas_lower_bound: evm::intrinsic_gas_lower_bound(&tx.data).unwrap(),
        required_signers: vec![tx.from.clone()],
        unsigned_transaction: Some(evm::unsigned(&tx).unwrap()),
        rpc_transaction: Some(tx.rpc_parameters()),
        transaction: Some(tx),
        signed: false,
        submitted: false,
        independent_production_verification: false,
        preparation_hash: "e".repeat(64),
    };
    (component, fees)
}

#[test]
fn rollup_reserve_enforces_budget_and_native_balance_independently() {
    let (base, mut fees) = initial();
    let apply = |fees: &FeeContext, balance| {
        apply_op_fees(
            base.clone(),
            fees,
            &amount(balance),
            &"1".repeat(64),
            amount(90),
            amount(120),
            amount(30),
        )
    };
    let ready = apply(&fees, 100_150).unwrap();
    assert_eq!(ready["ready"], true);
    assert_eq!(ready["max_network_fee"], "100150");
    assert_eq!(ready["op_fees"]["execution_reserve"], "100000");
    assert_eq!(ready["op_fees"]["total_reserve"], "100150");
    assert_eq!(
        ready["unsigned_transaction"],
        json!(base.unsigned_transaction)
    );
    let blocked = apply(&fees, 100_149).unwrap();
    assert_eq!(blocked["ready"], false);
    assert_eq!(blocked["blockers"], json!(["INSUFFICIENT_EVM_FEE_BALANCE"]));
    for key in ["transaction", "unsigned_transaction", "rpc_transaction"] {
        assert_eq!(blocked.get(key), Some(&Value::Null));
    }
    fees.max_network_fee = amount(100_149);
    assert_eq!(
        apply(&fees, 100_150).unwrap_err().0,
        "PREPARATION_EVM_FEE_BUDGET"
    );
}

#[test]
fn rollup_commitment_binds_breakdown_oracle_and_fee_budget() {
    let (base, mut fees) = initial();
    let policy = AllowancePolicy {
        token: format!("0x{}", "12".repeat(20)),
        code_sha256: "a".repeat(64),
        mode: AllowanceMode::Decrement,
    };
    let commitment = |fees: &FeeContext, pin: &str, estimate, upper, operator| {
        let v = apply_op_fees(
            base.clone(),
            fees,
            &amount(100_150),
            &pin.repeat(64),
            amount(estimate),
            amount(upper),
            amount(operator),
        )
        .unwrap();
        let v = commit(v, &policy).unwrap();
        assert_eq!(v["op_fees"]["fee_context_hash"], hash(fees).unwrap());
        assert_eq!(v["max_network_fee"], "100150");
        v["preparation_hash"].as_str().unwrap().to_owned()
    };
    let original = commitment(&fees, "1", 90, 120, 30);
    assert_ne!(original, base.preparation_hash);
    assert_ne!(original, commitment(&fees, "1", 90, 119, 31));
    assert_ne!(original, commitment(&fees, "1", 91, 120, 30));
    assert_ne!(original, commitment(&fees, "2", 90, 120, 30));
    fees.max_network_fee = amount(100_151);
    assert_ne!(original, commitment(&fees, "1", 90, 120, 30));
}

#[test]
fn rollup_rejects_invalid_upper_bound_and_uint256_overflow() {
    let (base, mut fees) = initial();
    let max = Amount::from_be_bytes(&[255; 32]).unwrap();
    fees.max_network_fee = max.clone();
    let apply = |upper, operator| {
        apply_op_fees(
            base.clone(),
            &fees,
            &max,
            &"1".repeat(64),
            amount(90),
            upper,
            operator,
        )
        .unwrap_err()
        .0
    };
    assert_eq!(apply(amount(89), amount(1)), "EVM_RPC_L1_FEE_BOUND");
    assert_eq!(apply(max.clone(), amount(0)), "AMOUNT_OVERFLOW");
    assert_eq!(apply(amount(90), max.clone()), "AMOUNT_OVERFLOW");
}

fn config() -> Config {
    Config {
        url: "http://127.0.0.1:8545".into(),
        genesis_hash: format!("0x{}", "a".repeat(64)),
        executor: Executor {
            target: format!("0x{}", "11".repeat(20)),
            chain_key: "evm:56".into(),
            code_sha256: "b".repeat(64),
        },
        token_code_sha256: BTreeMap::new(),
        max_allowance_code_sha256: BTreeMap::new(),
        pool_code_sha256: BTreeMap::new(),
        factory_code_sha256: "c".repeat(64),
        op_oracle_code_sha256: None,
    }
}

#[test]
fn allowance_mode_is_pinned_to_the_sold_token_and_bound_even_when_blocked() {
    let mut cfg = config();
    let sell = format!("0x{}", "12".repeat(20));
    let buy = format!("0x{}", "34".repeat(20));
    let pin = "a".repeat(64);
    for token in [&sell, &buy] {
        cfg.token_code_sha256.insert(token.clone(), pin.clone());
    }
    cfg.max_allowance_code_sha256
        .insert(buy.clone(), pin.clone());
    let default = cfg.allowance_policy(&sell).unwrap();
    assert_eq!(default.mode, AllowanceMode::Decrement);
    assert!(default.validate(&buy).is_err());
    cfg.max_allowance_code_sha256.insert(sell.clone(), pin);
    let explicit = cfg.allowance_policy(&sell).unwrap();
    assert_eq!(explicit.mode, AllowanceMode::PreserveMax);
    for ready in [true, false] {
        let result = json!({"ready":ready, "preparation_hash":"previous"});
        let a = commit(result.clone(), &default).unwrap();
        let b = commit(result, &explicit).unwrap();
        assert_eq!(a["allowance_policy"]["mode"], "DECREMENT");
        assert_eq!(b["allowance_policy"]["mode"], "PRESERVE_MAX");
        assert_ne!(a["preparation_hash"], b["preparation_hash"]);
    }
    cfg.token_code_sha256.insert(sell.clone(), "b".repeat(64));
    assert_eq!(cfg.allowance_policy(&sell).unwrap_err().0, POLICY_ERROR);
    cfg.token_code_sha256.remove(&sell);
    assert_eq!(cfg.allowance_policy(&buy).unwrap_err().0, POLICY_ERROR);
}

#[test]
fn base_funding_requires_the_archived_maximum_allowance_behaviour() {
    use AllowanceMode::{Decrement, PreserveMax};
    let max = Amount::from_be_bytes(&[0xff; 32]).unwrap();
    let mut bytes = [0xff; 32];
    bytes[31] = 0xfe;
    let finite = Amount::from_be_bytes(&bytes).unwrap();
    for (token, pin, expected, wrong) in [
        (BASE_WETH, BASE_WETH_SHA, PreserveMax, Decrement),
        (BASE_USDC, BASE_USDC_SHA, Decrement, PreserveMax),
    ] {
        let mut cfg = config();
        cfg.executor.chain_key = "evm:8453".into();
        cfg.token_code_sha256.insert(token.into(), pin.into());
        for mode in [expected, wrong] {
            cfg.max_allowance_code_sha256.clear();
            if mode == PreserveMax {
                cfg.max_allowance_code_sha256
                    .insert(token.into(), pin.into());
            }
            let policy = cfg.allowance_policy(token).unwrap();
            policy.validate_funding(8453, &amount(0)).unwrap();
            policy.validate_funding(8453, &finite).unwrap();
            if mode == expected {
                policy.validate_funding(8453, &max).unwrap();
            } else {
                assert_eq!(
                    policy.validate_funding(8453, &max).unwrap_err().0,
                    POLICY_ERROR
                );
            }
            if token == BASE_USDC {
                assert_eq!(
                    policy.validate_funding(10, &finite).unwrap_err().0,
                    POLICY_ERROR
                );
                let other = AllowancePolicy {
                    token: IMPLEMENTATION.into(),
                    ..policy
                };
                assert_eq!(
                    other.validate_funding(8453, &max).unwrap_err().0,
                    POLICY_ERROR
                );
            } else {
                policy.validate_funding(10, &max).unwrap();
            }
        }
    }
}

#[test]
fn op_and_bsc_runtime_rules_bind_chain_token_and_code() {
    use AllowanceMode::{Decrement, PreserveMax};
    let max = Amount::from_be_bytes(&[0xff; 32]).unwrap();
    for (chain, token, pin, expected, event) in [
        (10, OP_USDC, OP_USDC_SHA, Decrement, false),
        (10, BASE_WETH, OP_WETH_SHA, PreserveMax, false),
        (56, BSC_USDT, BSC_USDT_SHA, Decrement, true),
        (56, BSC_WBNB, BSC_WBNB_SHA, PreserveMax, false),
    ] {
        let other_chain = if chain == 10 { 56 } else { 10 };
        assert!(!admitted_runtime(chain, IMPLEMENTATION, pin));
        for mode in [PreserveMax, Decrement] {
            let mut policy = AllowancePolicy {
                token: token.into(),
                code_sha256: pin.into(),
                mode,
            };
            assert_eq!(policy.emits_transfer_from_approval(chain), event);
            assert!(!policy.emits_transfer_from_approval(other_chain));
            assert!(policy.validate_funding(other_chain, &amount(0)).is_err());
            policy.validate_funding(chain, &amount(0)).unwrap();
            policy.validate_funding(chain, &amount(42)).unwrap();
            assert_eq!(
                policy.validate_funding(chain, &max).is_ok(),
                mode == expected
            );
            policy.code_sha256 = "a".repeat(64);
            policy.validate_funding(chain, &max).unwrap();
            assert!(!policy.emits_transfer_from_approval(chain));
        }
    }
}

#[test]
fn only_rollup_chains_require_an_oracle_pin() {
    let mut config = config();
    assert_eq!(oracle_pin(&config).unwrap(), None);
    let pin = "d".repeat(64);
    config.op_oracle_code_sha256 = Some(pin.clone());
    assert_eq!(oracle_pin(&config).unwrap_err().0, "EVM_RPC_CONFIG");
    for chain in ["evm:10", "evm:8453"] {
        config.executor.chain_key = chain.into();
        for bad in [None, Some("0".repeat(64)), Some("F".repeat(64))] {
            config.op_oracle_code_sha256 = bad;
            assert_eq!(oracle_pin(&config).unwrap_err().0, "EVM_RPC_CONFIG");
        }
        config.op_oracle_code_sha256 = Some(pin.clone());
        assert_eq!(oracle_pin(&config).unwrap(), Some(pin.as_str()));
    }
}
