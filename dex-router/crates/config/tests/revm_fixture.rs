use serde_json::{json, Value};
use xone_config::*;
fn configured() -> Value {
    let base = load("../../config/config-test.yaml", "dex-router")
        .unwrap()
        .config;
    let mut value = serde_json::to_value(base).unwrap();
    value["simulation"] = json!({"backend":"revm-fixture","rpc_url":"","max_gas":15_000_000,"max_state_reads":4096,"timeout_ms":1000,"allowed_targets":["0x0000000000000000000000000000000000000001"],"state_file":"fixtures/evm-state.json","max_state_bytes":8_388_608,"max_instructions":2_000_000,"max_memory_bytes":67_108_864,"concurrency":2});
    value
}
#[test]
fn arbitrum_fee_source_requires_explicit_chain_admission() {
    let mut c: Config = serde_json::from_value(configured()).unwrap();
    assert!(c.simulation.arbitrum_fee_rpc_url.is_none());
    let endpoint = "http://127.0.0.1:18901";
    c.simulation.arbitrum_fee_rpc_url = Some(endpoint.into());
    c.chains[0].rpc_urls = vec![endpoint.into()];
    assert!(c.validate("dex-router").is_err());
    c.chains[0].key = "evm:42161".into();
    c.validate("dex-router").unwrap();
    c.chains[0].rpc_urls.clear();
    assert!(c.validate("dex-router").is_err());
    for url in [
        "",
        "file:///node",
        "http://user@localhost",
        "https://localhost/#node",
    ] {
        c.chains[0].rpc_urls = vec![url.into()];
        c.simulation.arbitrum_fee_rpc_url = Some(url.into());
        assert!(c.validate("dex-router").is_err());
    }
}

#[test]
fn local_revm_configuration_is_explicit_and_bounded() {
    let config: Config = serde_json::from_value(configured()).unwrap();
    config.validate("dex-router").unwrap();
    for (field, value) in [
        ("state_file", json!("")),
        ("rpc_url", json!("http://127.0.0.1:8545")),
        ("max_state_bytes", json!(0)),
        ("max_state_bytes", json!(16_777_217)),
        ("max_instructions", json!(0)),
        ("max_instructions", json!(100_000_001)),
        ("max_memory_bytes", json!(0)),
        ("max_memory_bytes", json!(67_108_865)),
        ("concurrency", json!(0)),
        ("concurrency", json!(9)),
        ("allowed_targets", json!([])),
        ("allowed_targets", json!(["not-an-address"])),
        (
            "allowed_targets",
            json!(["0x0000000000000000000000000000000000000000"]),
        ),
    ] {
        let mut v = configured();
        v["simulation"][field] = value;
        let c: Config = serde_json::from_value(v).unwrap();
        assert!(c.validate("dex-router").is_err(), "{field}");
    }
}
#[test]
fn local_revm_settings_cannot_hide_in_a_disabled_backend() {
    for mode in ["disabled", "evm-rpc"] {
        let mut v = configured();
        v["simulation"]["backend"] = json!(mode);
        let c: Config = serde_json::from_value(v).unwrap();
        assert!(c.validate("dex-router").is_err());
    }
}

#[test]
fn verified_rpc_state_requires_an_explicit_configured_evm_chain() {
    let mut value = configured();
    value["simulation"]["evm_cancun_verified_rpc_state"] = json!(true);
    let mut config: Config = serde_json::from_value(value).unwrap();
    assert!(config.validate("dex-router").is_err());
    let chain = config
        .chains
        .iter_mut()
        .find(|chain| chain.key.starts_with("evm:"))
        .unwrap();
    config.simulation.evm_cancun_verified_chain = chain.key.clone();
    assert!(config.validate("dex-router").is_err());
    let chain = config
        .chains
        .iter_mut()
        .find(|chain| chain.key == config.simulation.evm_cancun_verified_chain)
        .unwrap();
    chain.genesis_hash = format!("0x{}", "ab".repeat(32));
    chain.rpc_urls = vec!["http://127.0.0.1:19999".into()];
    config.validate("dex-router").unwrap();
}

#[test]
fn evm_simulation_profiles_bind_chain_targets_and_verification_policy() {
    let mut config: Config = serde_json::from_value(configured()).unwrap();
    let first = config.chains.iter_mut().find(|chain| chain.key == "evm:31337").unwrap();
    first.genesis_hash = format!("0x{}", "ab".repeat(32));
    first.rpc_urls = vec!["http://127.0.0.1:19999".into()];
    let mut second = first.clone();
    second.key = "evm:31338".into();
    config.chains.push(second);

    let sim = &mut config.simulation;
    sim.state_file.clear();
    let first = EvmSimulationProfile {
        state_file: "fixtures/first.json".into(),
        pancake_prepared_rpc: false,
        allowed_targets: std::mem::take(&mut sim.allowed_targets),
        cancun_verified: true,
        cancun_rpc_state: true,
        prague_verified: false,
        prague_rpc_state: false,
        osaka_verified: false,
        osaka_rpc_state: false,
        native_valuation: None,
    };
    let second = EvmSimulationProfile {
        state_file: "fixtures/second.json".into(),
        pancake_prepared_rpc: false,
        allowed_targets: vec!["0x0000000000000000000000000000000000000002".into()],
        cancun_verified: false,
        cancun_rpc_state: false,
        prague_verified: false,
        prague_rpc_state: false,
        osaka_verified: false,
        osaka_rpc_state: false,
        native_valuation: None,
    };
    sim.evm_profiles.insert("evm:31337".into(), first);
    sim.evm_profiles.insert("evm:31338".into(), second);
    config.validate("dex-router").unwrap();
    let sim = &config.simulation;
    assert!(sim.evm_cancun_rpc_state("evm:31337"));
    assert!(!sim.evm_cancun_verified("evm:31338"));
    assert_ne!(sim.evm_allowed_targets("evm:31337"), sim.evm_allowed_targets("evm:31338"));
    assert!(sim.evm_allowed_targets("evm:99").is_empty());

    let mut conflicting_legacy = config.clone();
    conflicting_legacy.simulation.state_file = "fixtures/legacy.json".into();
    assert!(conflicting_legacy.validate("dex-router").is_err());
    config.simulation.evm_profiles.get_mut("evm:31338").unwrap().cancun_rpc_state = true;
    assert!(config.validate("dex-router").is_err());
}

#[test]
fn pancake_prepared_rpc_requires_an_exclusive_pinned_bsc_profile() {
    const ROUTER: &str = "0x1b81d678ffb9c0263b24a97847620c99d213eb14";
    const OTHER: &str = "0x0000000000000000000000000000000000000001";
    let mut v = configured();
    v["chains"][0]["key"] = json!("evm:56");
    v["chains"][0]["genesis_hash"] =
        json!("0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b");
    v["chains"][0]["rpc_urls"] = json!(["http://127.0.0.1:19999"]);
    v["api"]["pancake_v3_preparation"] = json!({
        "token_code_sha256": {
            "0x0000000000000000000000000000000000000010": "11".repeat(32),
            "0x0000000000000000000000000000000000000020": "22".repeat(32)
        },
        "timeout_ms": 5000, "max_calls": 64, "max_response_bytes": 1 << 20
    });
    let sim = &mut v["simulation"];
    sim.as_object_mut().unwrap().remove("state_file");
    sim["allowed_targets"] = json!([]);
    sim["evm_profiles"] = json!({
        "evm:56": {"pancake_prepared_rpc": true, "allowed_targets": [ROUTER]}
    });
    let c: Config = serde_json::from_value(v.clone()).unwrap();
    c.validate("dex-router").unwrap();
    let profile = &c.simulation.evm_profiles["evm:56"];
    assert!(profile.state_file.is_empty());
    assert_eq!(
        serde_json::to_value(profile).unwrap(),
        v["simulation"]["evm_profiles"]["evm:56"]
    );

    let valuation = json!({
        "observations_file": "fixtures/prices.json",
        "policies": [{
            "source_id": "configured-oracle", "chain_key": "evm:56",
            "genesis_hash": c.chains[0].genesis_hash,
            "token": "0x0000000000000000000000000000000000000010",
            "signers": {"a":"11".repeat(32),"b":"22".repeat(32),"c":"33".repeat(32)},
            "threshold": 2, "max_age_ms": 60000, "max_validity_ms": 60000
        }]
    });
    for (field, value) in [
        ("pancake_prepared_rpc", json!(false)),
        ("state_file", json!("fixtures/legacy.json")),
        ("allowed_targets", json!([])),
        ("allowed_targets", json!([OTHER])),
        ("allowed_targets", json!([ROUTER, OTHER])),
        ("native_valuation", valuation.clone()),
        ("cancun_verified", json!(true)),
        ("cancun_rpc_state", json!(true)),
        ("prague_verified", json!(true)),
        ("prague_rpc_state", json!(true)),
        ("osaka_verified", json!(true)),
        ("osaka_rpc_state", json!(true)),
    ] {
        let mut bad = v.clone();
        bad["simulation"]["evm_profiles"]["evm:56"][field] = value;
        let bad: Config = serde_json::from_value(bad).unwrap();
        assert!(bad.validate("dex-router").is_err(), "{field}");
    }
    let mut bad = c.clone();
    bad.api.pancake_v3_preparation = None;
    assert!(bad.validate("dex-router").is_err());
    let mut bad = c.clone();
    bad.chains[0].rpc_urls.clear();
    assert!(bad.validate("dex-router").is_err());
    let mut bad = c.clone();
    bad.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    assert!(bad.validate("dex-router").is_err());
    let mut other = c.chains[0].clone();
    other.key = "evm:31338".into();
    let mut bad = c;
    bad.chains.push(other);
    let profile = bad.simulation.evm_profiles.remove("evm:56").unwrap();
    bad.simulation.evm_profiles.insert("evm:31338".into(), profile);
    assert!(bad.validate("dex-router").is_err());

    // A file-backed profile still accepts its original representation and policy.
    let legacy = json!({
        "state_file": "fixtures/legacy.json", "allowed_targets": [ROUTER],
        "native_valuation": valuation
    });
    v["simulation"]["evm_profiles"]["evm:56"] = legacy.clone();
    let c: Config = serde_json::from_value(v).unwrap();
    c.validate("dex-router").unwrap();
    let profile = &c.simulation.evm_profiles["evm:56"];
    assert!(!profile.pancake_prepared_rpc);
    assert_eq!(serde_json::to_value(profile).unwrap(), legacy);
}
