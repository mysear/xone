use xone_config::load;
#[test]
fn solana_priority_fee_requires_candidate_execution_and_a_safe_cu_product() {
    let mut c = load("../../config/config-test.yaml", "dex-router")
        .unwrap()
        .config;
    assert!(serde_json::to_value(&c.simulation)
        .unwrap()
        .get("solana_compute_unit_price_micro_lamports")
        .is_none());
    c.simulation.solana_compute_unit_price_micro_lamports = 1;
    assert!(c.validate("dex-router").is_err());
    c.simulation.solana_candidate_cost_max_plans = 4;
    c.api.solana_runtime_manifest = "test/contracts/sbf-runtime/rpc-capture.json".into();
    let chain = c
        .chains
        .iter_mut()
        .find(|c| c.key.starts_with("solana:"))
        .unwrap();
    chain.rpc_urls = vec!["http://127.0.0.1:8899".into()];
    c.simulation.solana_compute_unit_price_micro_lamports = u64::MAX / 1_400_000;
    c.validate("dex-router").unwrap();
    c.simulation.solana_compute_unit_price_micro_lamports += 1;
    assert!(c.validate("dex-router").is_err());
}

#[test]
fn optional_solana_runtime_manifest_is_explicit_bounded_and_omitted_by_default() {
    let c = load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    assert!(!serde_json::to_value(&c.config.api)
        .unwrap()
        .as_object()
        .unwrap()
        .contains_key("solana_runtime_manifest"));
    for path in [
        "test/contracts/sbf-runtime/meteora.json",
        "/tmp/xone-local-runtime.json",
    ] {
        let mut v = c.config.clone();
        v.api.solana_runtime_manifest = path.into();
        v.validate("dex-router").unwrap();
    }
    for path in ["x\0bad".to_string(), "a".repeat(4097)] {
        let mut v = c.config.clone();
        v.api.solana_runtime_manifest = path;
        assert!(v.validate("dex-router").is_err());
    }
}
