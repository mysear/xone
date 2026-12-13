use serde_json::{json, Value};
use xone_config::{Config, EvmPreparationConfig};
fn config() -> Config {
    xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap()
    .config
}
fn declaration() -> EvmPreparationConfig {
    serde_json::from_value(json!({"router":"0x0000000000000000000000000000000000000100","router_code_sha256":"11".repeat(32),
        "factory":"0x0000000000000000000000000000000000000200","factory_code_sha256":xone_domain::v2_swap::FACTORY_CODE_SHA256,
        "token_code_sha256":{"0x0000000000000000000000000000000000000010":"22".repeat(32),"0x0000000000000000000000000000000000000020":"33".repeat(32)},
        "timeout_ms":5000,"max_calls":128,"max_response_bytes":2097152})).unwrap()
}

fn direct_v2() -> xone_config::DirectV2PreparationConfig {
    serde_json::from_value(json!({
        "executor":declaration().router,
        "executor_code_sha256":"11".repeat(32),
        "factory_code_sha256":xone_domain::v2_swap::PANCAKE_FACTORY_CODE_SHA256,
        "token_code_sha256":declaration().token_code_sha256,
        "pool_code_sha256":{"0x0000000000000000000000000000000000000300":
            xone_domain::v2_swap::PANCAKE_PAIR_CODE_SHA256}
    }))
    .unwrap()
}

#[test]
fn direct_v2_requires_one_pinned_chain_and_the_matching_oracle_policy() {
    let mut c = config();
    assert!(serde_json::to_value(&c.api)
        .unwrap()
        .get("direct_v2_preparation")
        .is_none());
    c.chains[0].key = "evm:56".into();
    c.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    c.chains[0].rpc_urls = vec!["http://127.0.0.1:19999".into()];
    c.api
        .direct_v2_preparation
        .insert("evm:56".into(), direct_v2());
    c.validate("dex-router").unwrap();
    for urls in [
        vec![],
        vec!["https://a.example", "https://b.example"],
        vec!["http://a.example"],
        vec!["https://user@a.example"],
        vec!["https://a.example/#fragment"],
    ] {
        let mut changed = c.clone();
        changed.chains[0].rpc_urls = urls.into_iter().map(String::from).collect();
        assert_eq!(
            changed.validate("dex-router").unwrap_err().0,
            "DIRECT_V2_PREPARATION_CONFIG"
        );
    }
    c.chains[0].genesis_hash = format!("0x{}", "00".repeat(32));
    assert_eq!(
        c.validate("dex-router").unwrap_err().0,
        "DIRECT_V2_PREPARATION_CONFIG"
    );
    let mut p = direct_v2();
    assert!(p.validate("evm:8453").is_err());
    p.op_oracle_code_sha256 = Some("ab".repeat(32));
    p.validate("evm:8453").unwrap();
    p.validate("evm:10").unwrap();
    assert!(p.validate("evm:56").is_err());
    assert!(p.validate("evm:1").is_err());
    p.op_oracle_code_sha256 = Some("00".repeat(32));
    assert!(p.validate("evm:10").is_err());
}

#[test]
fn direct_v2_storage_layouts_require_distinct_slots_and_matching_token_pins() {
    let token = "0x0000000000000000000000000000000000000010";
    let other = "0x0000000000000000000000000000000000000099";
    let mut source = serde_json::to_value(direct_v2()).unwrap();
    assert!(source.get("token_storage_layouts").is_none());
    let layout = json!({"code_sha256":"22".repeat(32),"balance_slot":0,"allowance_slot":u32::MAX});
    source["token_storage_layouts"] = json!({(token):layout});
    let valid: xone_config::DirectV2PreparationConfig =
        serde_json::from_value(source.clone()).unwrap();
    valid.validate("evm:56").unwrap();
    assert_eq!(serde_json::to_value(valid).unwrap(), source);
    for (field, value) in [
        ("balance_slot", json!(-1)),
        ("allowance_slot", json!(1u64 << 32)),
        ("balance_slot", json!("0")),
        ("proxy", json!(true)),
    ] {
        let mut bad = source.clone();
        bad["token_storage_layouts"][token][field] = value;
        assert!(serde_json::from_value::<xone_config::DirectV2PreparationConfig>(bad).is_err());
    }
    for layouts in [
        json!({(other):layout}),
        json!({(token):{"code_sha256":"33".repeat(32),"balance_slot":0,"allowance_slot":1}}),
        json!({(token):{"code_sha256":"22".repeat(32),"balance_slot":1,"allowance_slot":1}}),
    ] {
        source["token_storage_layouts"] = layouts;
        let bad: xone_config::DirectV2PreparationConfig =
            serde_json::from_value(source.clone()).unwrap();
        assert_eq!(
            bad.validate("evm:56").unwrap_err().0,
            "DIRECT_V2_PREPARATION_CONFIG"
        );
    }
}

#[test]
fn direct_v2_base_layouts_bind_archived_runtimes_and_reject_proxy_reuse() {
    let usdc = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
    let weth = "0x4200000000000000000000000000000000000006";
    let mut cfg = direct_v2();
    cfg.op_oracle_code_sha256 = Some("ab".repeat(32));
    for (address, sha, slot) in [
        (
            usdc,
            "98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607",
            9,
        ),
        (
            weth,
            "667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735",
            3,
        ),
    ] {
        cfg.token_code_sha256.insert(address.into(), sha.into());
        // Preparation alone does not require a storage layout.
        cfg.validate("evm:8453").unwrap();
        cfg.token_storage_layouts.insert(
            address.into(),
            xone_config::DirectV2TokenStorageLayout {
                code_sha256: sha.into(),
                balance_slot: slot,
                allowance_slot: slot + 1,
            },
        );
        cfg.validate("evm:8453").unwrap();
        for (balance, allowance, code) in [
            (slot + 2, slot + 1, sha),
            (slot, slot + 2, sha),
            (slot, slot + 1, "ab".repeat(32).as_str()),
        ] {
            let mut bad = cfg.clone();
            let layout = bad.token_storage_layouts.get_mut(address).unwrap();
            layout.balance_slot = balance;
            layout.allowance_slot = allowance;
            layout.code_sha256 = code.into();
            bad.token_code_sha256.insert(address.into(), code.into());
            assert!(bad.validate("evm:8453").is_err());
        }
    }
    assert!(cfg.validate("evm:10").is_err());
    let other = "0x0000000000000000000000000000000000000010";
    let proxy = cfg.token_storage_layouts.remove(usdc).unwrap();
    cfg.token_code_sha256
        .insert(other.into(), proxy.code_sha256.clone());
    cfg.token_storage_layouts.insert(other.into(), proxy);
    assert!(cfg.validate("evm:8453").is_err());
}

#[test]
fn direct_v2_checks_runtime_pins_aliases_and_allowance_subset() {
    let mut p = direct_v2();
    assert!(p.max_allowance_code_sha256.is_empty());
    p.max_allowance_code_sha256 = p.token_code_sha256.clone();
    p.validate("evm:56").unwrap();
    let source = serde_json::to_value(p).unwrap();
    for (field, value) in [
        ("executor", json!(xone_domain::v2_swap::PANCAKE_FACTORY)),
        (
            "executor",
            json!("0x0000000000000000000000000000000000000010"),
        ),
        ("executor_code_sha256", json!("00".repeat(32))),
        ("factory_code_sha256", json!("aa".repeat(32))),
        ("pool_code_sha256", json!({})),
        (
            "pool_code_sha256",
            json!({"0x0000000000000000000000000000000000000010":
            xone_domain::v2_swap::PANCAKE_PAIR_CODE_SHA256}),
        ),
        (
            "max_allowance_code_sha256",
            json!({"0x0000000000000000000000000000000000000010":"ff".repeat(32)}),
        ),
        (
            "max_allowance_code_sha256",
            json!({"0x0000000000000000000000000000000000000099":"ff".repeat(32)}),
        ),
    ] {
        let mut changed = source.clone();
        changed[field] = value;
        let p: xone_config::DirectV2PreparationConfig = serde_json::from_value(changed).unwrap();
        assert!(p.validate("evm:56").is_err(), "{field}");
    }
}

#[test]
fn pancake_witness_requires_pinned_preparation_and_distinct_operator() {
    let mut c = config();
    assert!(c.api.pancake_receipt_witness_rpc.is_empty());
    assert!(serde_json::to_value(&c.api)
        .unwrap()
        .get("pancake_receipt_witness_rpc")
        .is_none());
    c.chains[0].key = "evm:56".into();
    c.chains[0].genesis_hash =
        "0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b".into();
    c.chains[0].rpc_urls = vec!["http://127.0.0.1:19999".into()];
    c.api.pancake_receipt_witness_rpc = "http://localhost:20000".into();
    assert_eq!(
        c.validate("dex-router").unwrap_err().0,
        "PANCAKE_RECEIPT_WITNESS_CONFIG"
    );
    c.api.pancake_v3_preparation = Some(xone_config::PancakeV3PreparationConfig {
        token_code_sha256: declaration().token_code_sha256,
        timeout_ms: 5000,
        max_calls: 64,
        max_response_bytes: 1 << 20,
    });
    c.validate("dex-router").unwrap();
    for invalid in [
        "http://localhost:19999/other",
        "http://user@localhost:20000",
        "file:///tmp/witness",
    ] {
        c.api.pancake_receipt_witness_rpc = invalid.into();
        assert_eq!(
            c.validate("dex-router").unwrap_err().0,
            "PANCAKE_RECEIPT_WITNESS_CONFIG"
        );
    }
}
#[test]
fn explicit_operator_declaration_is_optional_and_requires_one_pinned_evm_chain() {
    let mut c = config();
    assert!(c.api.evm_preparation.is_empty());
    assert!(c.validate("dex-router").is_ok());
    c.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    c.chains[0].rpc_urls = vec!["http://127.0.0.1:19999".into()];
    c.api
        .evm_preparation
        .insert(c.chains[0].key.clone(), declaration());
    assert!(c.validate("dex-router").is_ok());
    let mut bad = c.clone();
    bad.chains[0].rpc_urls.push("http://127.0.0.1:20000".into());
    assert!(bad.validate("dex-router").is_err());
    let mut bad = c.clone();
    bad.chains[0].genesis_hash = "".into();
    assert!(bad.validate("dex-router").is_err());
    let mut bad = c;
    let declared = bad.api.evm_preparation.remove(&bad.chains[0].key).unwrap();
    bad.api.evm_preparation.insert("evm:999".into(), declared);
    assert!(bad.validate("dex-router").is_err());
}
#[test]
fn bad_identity_and_budget_configurations_are_rejected() {
    let source = serde_json::to_value(declaration()).unwrap();
    for (field, value) in [
        (
            "router",
            json!("0x0000000000000000000000000000000000000000"),
        ),
        ("router_code_sha256", json!("00".repeat(32))),
        ("factory_code_sha256", json!("aa".repeat(32))),
        ("token_code_sha256", json!({})),
        ("timeout_ms", json!(15001)),
        ("max_calls", json!(31)),
        ("max_response_bytes", json!(16777217)),
    ] {
        let mut changed = source.clone();
        changed[field] = value;
        let c: EvmPreparationConfig = serde_json::from_value(changed).unwrap();
        assert!(c.validate().is_err(), "{field}");
    }
    let mut unknown: Value = source;
    unknown["trust_me"] = true.into();
    assert!(serde_json::from_value::<EvmPreparationConfig>(unknown).is_err());
}

#[test]
fn base_witness_requires_an_enabled_split_and_one_pinned_primary() {
    let mut c = config();
    assert!(c.api.base_receipt_witness_rpc.is_empty());
    assert!(serde_json::to_value(&c.api)
        .unwrap()
        .get("base_receipt_witness_rpc")
        .is_none());
    c.api.base_receipt_witness_rpc = "https://witness.example".into();
    c.chains[0].key = "evm:8453".into();
    c.chains[0].rpc_urls = vec!["https://primary.example".into()];
    c.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    assert_eq!(
        c.validate("dex-router").unwrap_err().0,
        "BASE_RECEIPT_WITNESS_CONFIG"
    );
    let target = "0x0000000000000000000000000000000000002090";
    c.simulation.allowed_targets.push(target.into());
    c.api.base_v3_split_execution.insert(
        "evm:8453".into(),
        serde_json::from_value(json!({"target":target,"code_sha256":"ab".repeat(32)})).unwrap(),
    );
    c.validate("dex-router").unwrap();
    for urls in [
        vec![],
        vec!["https://witness.example/rpc".into()],
        vec!["https://a.example".into(), "https://b.example".into()],
    ] {
        let mut changed = c.clone();
        changed.chains[0].rpc_urls = urls;
        assert_eq!(
            changed.validate("dex-router").unwrap_err().0,
            "BASE_RECEIPT_WITNESS_CONFIG"
        );
    }
    c.chains[0].genesis_hash = format!("0x{}", "00".repeat(32));
    assert_eq!(
        c.validate("dex-router").unwrap_err().0,
        "BASE_RECEIPT_WITNESS_CONFIG"
    );
}

#[test]
fn base_witness_rejects_known_aliases_and_only_allows_local_plaintext_pairs() {
    use xone_config::validate_base_receipt_witness as validate;
    validate("https://a.example/rpc", "https://b.example/rpc").unwrap();
    validate("http://127.0.0.1:9000", "http://[::1]:9001").unwrap();
    for (a, b) in [
        ("https://a.example:444", "https://A.Example./path"),
        ("https://base.alchemy.com", "https://rpc.blastapi.io"),
        ("https://192.0.2.1", "https://[::ffff:192.0.2.1]"),
        ("http://127.0.0.1:9000", "http://localhost:9000"),
        ("https://127.0.0.1", "https://a.example"),
        ("https://[::]", "https://a.example"),
        ("http://a.example", "https://b.example"),
        ("https://user:pass@a.example", "https://b.example"),
        ("https://@a.example", "https://b.example"),
        ("https://a.example:0", "https://b.example"),
        ("https://a.example/#x", "https://b.example"),
        ("https://a.example\n", "https://b.example"),
        ("garbage", "https://b.example"),
    ] {
        for (primary, witness) in [(a, b), (b, a)] {
            assert_eq!(
                validate(primary, witness).unwrap_err().0,
                "BASE_RECEIPT_WITNESS_CONFIG"
            );
        }
    }
}

#[test]
fn lfj_witness_needs_a_distinct_source_and_either_avalanche_executor() {
    let mut c = config();
    assert!(c.api.lfj_receipt_witness_rpc.is_empty());
    assert!(serde_json::to_value(&c.api)
        .unwrap()
        .get("lfj_receipt_witness_rpc")
        .is_none());
    let reject = |c: &Config| {
        assert_eq!(
            c.validate("dex-router").unwrap_err().0,
            "LFJ_RECEIPT_WITNESS_CONFIG"
        );
    };
    c.api.lfj_receipt_witness_rpc = "https://rpc.blastapi.io".into();
    c.chains[0].key = "evm:43114".into();
    c.chains[0].rpc_urls = vec!["https://primary.example".into()];
    c.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    reject(&c);
    let executor = xone_config::LfjSingleExecutor {
        target: "0x0000000000000000000000000000000000002180".into(),
        code_sha256: "ab".repeat(32),
    };
    c.simulation.allowed_targets.push(executor.target.clone());
    c.api
        .lfj_single_execution
        .insert("evm:43114".into(), executor.clone());
    c.validate("dex-router").unwrap();
    c.api.lfj_single_execution.clear();
    c.api.lfj_v3_execution.insert("evm:43114".into(), executor);
    c.validate("dex-router").unwrap();
    for urls in [
        vec![],
        vec!["https://RPC.BLASTAPI.IO./x".into()],
        vec!["https://avalanche.alchemy.com".into()],
        vec!["https://a.example".into(), "https://b.example".into()],
    ] {
        let mut changed = c.clone();
        changed.chains[0].rpc_urls = urls;
        reject(&changed);
    }
    c.chains[0].genesis_hash = format!("0x{}", "00".repeat(32));
    reject(&c);
}

#[test]
fn lfj_single_requires_a_configured_avalanche_target_and_digest() {
    let mut c = config();
    let mut value = serde_json::to_value(&c).unwrap();
    assert!(value["api"].get("lfj_single_execution").is_none());
    let target = "0x0000000000000000000000000000000000002180";
    value["api"]["lfj_single_execution"] =
        json!({"evm:43114": {"target": target, "code_sha256": "ab".repeat(32)}});
    c = serde_json::from_value(value.clone()).unwrap();
    let reject = |config: &Config| {
        assert_eq!(
            config.validate("dex-router").unwrap_err().0,
            "LFJ_SINGLE_EXECUTION_CONFIG"
        );
    };
    c.simulation.allowed_targets.push(target.into());
    reject(&c);
    c.chains[0].key = "evm:43114".into();
    c.validate("dex-router").unwrap();
    let executor = c.api.lfj_single_execution["evm:43114"].clone();
    c.api.lfj_single_execution.insert("evm:1".into(), executor);
    reject(&c);
    c.api.lfj_single_execution.remove("evm:1");
    c.simulation.allowed_targets.clear();
    reject(&c);
    for (key, invalid) in [
        ("target", json!(xone_domain::singleton::ZERO_ADDRESS)),
        ("target", json!("0xAB")),
        ("code_sha256", json!("00".repeat(32))),
        ("code_sha256", json!("AA".repeat(32))),
        ("code_sha256", json!("ab")),
    ] {
        let mut entry = value["api"]["lfj_single_execution"]["evm:43114"].clone();
        entry[key] = invalid;
        let bad: xone_config::LfjSingleExecutor = serde_json::from_value(entry).unwrap();
        assert!(bad.validate().is_err());
    }
    value["api"]["lfj_single_execution"]["evm:43114"]["extra"] = true.into();
    assert!(serde_json::from_value::<Config>(value).is_err());
}

#[test]
fn lfj_v3_is_an_independent_avalanche_executor() {
    let mut c = config();
    assert!(serde_json::to_value(&c).unwrap()["api"]
        .get("lfj_v3_execution")
        .is_none());
    let executor = xone_config::LfjSingleExecutor {
        target: "0x0000000000000000000000000000000000002230".into(),
        code_sha256: "cd".repeat(32),
    };
    let chain = "evm:43114";
    let reject = |c: &Config| {
        assert_eq!(
            c.validate("dex-router").unwrap_err().0,
            "LFJ_V3_EXECUTION_CONFIG"
        )
    };
    c.api
        .lfj_v3_execution
        .insert(chain.into(), executor.clone());
    reject(&c);
    c.chains[0].key = chain.into();
    reject(&c);
    c.simulation.allowed_targets.push(executor.target.clone());
    c.validate("dex-router").unwrap();
    c.api
        .lfj_single_execution
        .insert(chain.into(), executor.clone());
    reject(&c);
    c.api.lfj_single_execution.clear();
    c.api.lfj_v3_execution.get_mut(chain).unwrap().code_sha256 = "00".repeat(32);
    reject(&c);
}

#[test]
fn base_slipstream_has_a_distinct_allowed_executor_and_supports_a_witness() {
    let mut c = config();
    assert!(serde_json::to_value(&c.api)
        .unwrap()
        .get("base_slipstream_execution")
        .is_none());
    let single = "0x0000000000000000000000000000000000002091";
    let split = "0x0000000000000000000000000000000000002090";
    let executor = |target: &str| xone_config::BaseV3SplitExecutor {
        target: target.into(),
        code_sha256: "ab".repeat(32),
    };
    c.api
        .base_slipstream_execution
        .insert("evm:8453".into(), executor(single));
    c.chains[0].key = "evm:8453".into();
    c.chains[0].rpc_urls = vec!["https://primary.example".into()];
    c.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    c.api.base_receipt_witness_rpc = "https://witness.example".into();
    assert_eq!(
        c.validate("dex-router").unwrap_err().0,
        "BASE_SLIPSTREAM_EXECUTION_CONFIG"
    );
    c.simulation.allowed_targets.push(single.into());
    c.validate("dex-router").unwrap();
    c.api
        .base_v3_split_execution
        .insert("evm:8453".into(), executor(single));
    assert_eq!(
        c.validate("dex-router").unwrap_err().0,
        "BASE_SLIPSTREAM_EXECUTION_CONFIG"
    );
    c.simulation.allowed_targets.push(split.into());
    c.api
        .base_v3_split_execution
        .insert("evm:8453".into(), executor(split));
    c.validate("dex-router").unwrap();
    c.api
        .base_slipstream_execution
        .insert("evm:1".into(), executor(single));
    assert_eq!(
        c.validate("dex-router").unwrap_err().0,
        "BASE_SLIPSTREAM_EXECUTION_CONFIG"
    );
}

#[test]
fn base_split_is_optional_and_only_uses_the_base_target_list() {
    let mut c = config();
    let mut value = serde_json::to_value(&c).unwrap();
    assert!(value["api"].get("base_v3_split_execution").is_none());
    let target = "0x0000000000000000000000000000000000002090";
    value["api"]["base_v3_split_execution"] =
        json!({"evm:8453": {"target": target, "code_sha256": "ab".repeat(32)}});
    c = serde_json::from_value(value.clone()).unwrap();
    c.simulation.allowed_targets.push(target.into());
    assert!(c.validate("dex-router").is_err()); // No Base chain.
    c.chains[0].key = "evm:8453".into();
    c.validate("dex-router").unwrap();
    let executor = c.api.base_v3_split_execution["evm:8453"].clone();
    c.api
        .base_v3_split_execution
        .insert("evm:1".into(), executor);
    assert!(c.validate("dex-router").is_err());
    c.api.base_v3_split_execution.remove("evm:1");
    c.simulation.allowed_targets.clear();
    assert!(c.validate("dex-router").is_err());
    let mut profiles = serde_json::to_value(&c).unwrap();
    profiles["simulation"]["evm_profiles"] = json!({
        "evm:1": {"state_file": "eth.json", "allowed_targets": [target]},
        "evm:8453": {"state_file": "base.json", "allowed_targets": []}
    });
    let wrong: Config = serde_json::from_value(profiles).unwrap();
    assert_eq!(
        wrong.validate("dex-router").unwrap_err().0,
        "BASE_V3_SPLIT_EXECUTION_CONFIG"
    );
    for (key, invalid) in [
        (
            "target",
            json!("0x0000000000000000000000000000000000000000"),
        ),
        ("target", json!("0xAB")),
        ("code_sha256", json!("00".repeat(32))),
        ("code_sha256", json!("AA".repeat(32))),
        ("code_sha256", json!("ab")),
    ] {
        let mut entry = value["api"]["base_v3_split_execution"]["evm:8453"].clone();
        entry[key] = invalid;
        let bad: xone_config::BaseV3SplitExecutor = serde_json::from_value(entry).unwrap();
        assert!(bad.validate().is_err());
    }
    value["api"]["base_v3_split_execution"]["evm:8453"]["extra"] = true.into();
    assert!(serde_json::from_value::<Config>(value).is_err());
}
