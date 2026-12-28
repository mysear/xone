#[test]
fn chain_age_can_only_tighten_baseline_and_quote_limits() {
    let service = if env!("CARGO_MANIFEST_DIR").contains("chain-parser-rust") {
        "chain-parser-rust"
    } else {
        "dex-router"
    };
    let mut cfg = xone_config::load("../../config/config-test.yaml", service)
        .unwrap()
        .config;
    assert!(serde_json::to_value(&cfg.chains[0])
        .unwrap()
        .get("max_state_age_ms")
        .is_none());
    for limit in [1, 315_360_000_000] {
        cfg.chains[0].max_state_age_ms = Some(limit);
        cfg.validate(service).unwrap();
    }
    for limit in [0, 315_360_000_001] {
        cfg.chains[0].max_state_age_ms = Some(limit);
        assert_eq!(
            cfg.validate(service).unwrap_err().0,
            "CHAIN_MAX_STATE_AGE_INVALID"
        );
    }

    cfg.startup.max_baseline_age_ms = 20_000;
    cfg.routing.max_state_age_ms = 5_000;
    let first = cfg.chains[0].key.clone();
    let mut second = cfg.chains[0].clone();
    second.key = "evm:8453".into();
    second.max_state_age_ms = None;
    cfg.chains.push(second);
    for (cap, baseline, quote) in [
        (None, 20_000, 5_000),
        (Some(3_000), 3_000, 3_000),
        (Some(8_000), 8_000, 5_000),
        (Some(30_000), 20_000, 5_000),
    ] {
        cfg.chains[0].max_state_age_ms = cap;
        assert_eq!(cfg.baseline_age_ms(&first), baseline);
        assert_eq!(cfg.state_age_ms(&first), quote);
        assert_eq!(cfg.baseline_age_ms("evm:8453"), 20_000);
        assert_eq!(cfg.state_age_ms("evm:8453"), 5_000);
    }
}

#[test]
fn baseline_attempt_budget_only_applies_to_online_rpc_owners() {
    let service = if env!("CARGO_MANIFEST_DIR").contains("chain-parser-rust") {
        "chain-parser-rust"
    } else {
        "dex-router"
    };
    let mut cfg = xone_config::load("../../config/config-test.yaml", service)
        .unwrap()
        .config;
    assert!(serde_json::to_value(&cfg.chains[0])
        .unwrap()
        .get("baseline_attempt_budget_ms")
        .is_none());
    for ms in [0, 1, 9_223_372_036_854, 9_223_372_036_855, u64::MAX] {
        cfg.chains[0].baseline_attempt_budget_ms = Some(ms);
        let result = cfg.validate(service);
        if service == "chain-parser-rust" && (1..=9_223_372_036_854).contains(&ms) {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().0, "CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID");
        }
    }
}

#[test]
fn evm_confirmation_policy_rejects_historical_pending_and_unknown_tags() {
    let mut snapshot = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        if env!("CARGO_MANIFEST_DIR").contains("chain-parser-rust") {
            "chain-parser-rust"
        } else {
            "dex-router"
        },
    )
    .unwrap();
    // Validate the public Go service configuration shape in either standalone compiler.
    snapshot.config.service.name = "chain-parser-go".into();
    snapshot.config.api.quote_view_budget = None;
    snapshot.config.state.engine = "pebble".into();
    snapshot.config.chains = vec![xone_config::Chain {
        key: "evm:31337".into(),
        owner_service: "chain-parser-go".into(),
        assignment_version: 1,
        genesis_hash: format!("0x{}", "ab".repeat(32)),
        rpc_urls: vec!["http://127.0.0.1:8545".into()],
        rpc_sources: None,
        pools: vec![],
        confirmation_tag: "latest".into(),
        auto_reorg_window: 32,
        analysis_interval_ms: 0,
        solana_rpc_account_batch_size: None,
        max_state_age_ms: None,
        baseline_attempt_budget_ms: None,
        solana_capture_execution_accounts: false,
    }];
    snapshot.config.chains[0].baseline_attempt_budget_ms = Some(5_000);
    for tag in ["latest", "safe", "finalized"] {
        snapshot.config.chains[0].confirmation_tag = tag.into();
        snapshot.config.validate("chain-parser-go").unwrap();
    }
    for tag in [
        "",
        "pending",
        "earliest",
        "0x1",
        "0x0",
        "123",
        "LATEST",
        "safe ",
        " finalized",
        "finalized\n",
        "confirmed",
        "private-input-must-not-leak",
    ] {
        snapshot.config.chains[0].confirmation_tag = tag.into();
        assert_eq!(
            snapshot.config.validate("chain-parser-go").unwrap_err().0,
            "CONFIG_CHAIN_CONFIRMATION"
        );
    }
}

#[test]
#[ignore = "requires this run's independent Go confirmation policy exports"]
fn current_go_evm_confirmation_policy_and_hashes_match() {
    let directory = std::path::PathBuf::from(
        std::env::var("XONE_CONFIRMATION_CONFIG_OUTPUT")
            .expect("current Go confirmation exports required"),
    );
    let values: serde_json::Value = serde_json::from_slice(
        &std::fs::read(directory.join("confirmation-vectors.json")).unwrap(),
    )
    .unwrap();
    let cases = values["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 15);
    for row in cases {
        let name = row["file"].as_str().unwrap();
        assert!(
            name.starts_with("confirmation-")
                && name.ends_with(".json")
                && !name.contains('/')
                && !name.contains('\\')
        );
        let actual = xone_config::load(directory.join(name), "chain-parser-go");
        if row["valid"] == true {
            let config = actual.unwrap();
            assert_eq!(config.public_hash, row["public_hash"]);
            assert_eq!(config.economic_hash, row["economic_hash"]);
            assert_eq!(config.config.chains[0].confirmation_tag, row["tag"]);
        } else {
            assert_eq!(actual.err().unwrap().0, row["error"].as_str().unwrap());
        }
    }
}
