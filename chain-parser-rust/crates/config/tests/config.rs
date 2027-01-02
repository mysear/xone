use xone_config::*;

#[test]
fn quote_queue_fields_are_optional_and_router_only() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    let mut api = serde_json::to_value(&cfg.api).unwrap();
    assert!(api.get("quote_queue_capacity").is_none());
    assert!(api.get("quote_queue_wait_ms").is_none());
    assert_eq!(cfg.api.quote_refresh_concurrency, 0);
    assert!(api.get("quote_refresh_concurrency").is_none());
    api["quote_refresh_concurrency"] = 4.into();
    cfg.api = serde_json::from_value(api.clone()).unwrap();
    assert_eq!(serde_json::to_value(&cfg.api).unwrap(), api);
    assert!(cfg.validate("chain-parser-rust").is_err());
    api.as_object_mut().unwrap().remove("quote_refresh_concurrency");
    api["quote_queue_capacity"] = 32.into();
    api["quote_queue_wait_ms"] = 500.into();
    cfg.api = serde_json::from_value(api.clone()).unwrap();
    assert_eq!(serde_json::to_value(&cfg.api).unwrap(), api);
    assert!(cfg.validate("chain-parser-rust").is_err());
}

#[test]
fn parser_rejects_explicit_quote_refresh_concurrency() {
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
    let dir = std::env::temp_dir().join(format!("xone-quote-refresh-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("config.json");
    for key in ["quote_refresh_concurrency", "Quote_Refresh_Concurrency"] {
        for value in [4.into(), 0.into(), serde_json::Value::Null] {
            doc["api"][key] = value;
            std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            let error = load(&path, "chain-parser-rust").err().expect("accepted router field");
            assert_eq!(error.0, "CONFIG_SCHEMA_MISMATCH", "{key}={}", doc["api"][key]);
        }
        doc["api"].as_object_mut().unwrap().remove(key);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn single_file_is_explicit_and_head_first() {
    let cfg = load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    assert_eq!(cfg.config.startup.mode, "HEAD_FIRST");
    assert!(!cfg.public_hash.is_empty());
    // Parser snapshots do not have a solver deadline and retain their original identity.
    let raw: serde_json::Value =
        serde_json::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
    let policy = serde_json::json!({
        "routing":raw["routing"],"simulation":raw["simulation"],"chains":raw["chains"]
    });
    assert_eq!(cfg.economic_hash, xone_domain::hash(&policy).unwrap());
}

#[test]
fn omitted_and_explicit_false_block_commit_flag_keep_fixed_public_hash() {
    let mut value: serde_json::Value =
        serde_json::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
    let dir = std::env::temp_dir().join(format!("xone-block-commit-hash-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let omitted_path = dir.join("omitted.json");
    let explicit_path = dir.join("explicit.json");
    std::fs::write(&omitted_path, serde_json::to_vec(&value).unwrap()).unwrap();
    value["service"]["solana_block_commits"] = false.into();
    std::fs::write(&explicit_path, serde_json::to_vec(&value).unwrap()).unwrap();
    let omitted = load(&omitted_path, "chain-parser-rust").unwrap();
    let explicit = load(&explicit_path, "chain-parser-rust").unwrap();
    std::fs::remove_dir_all(dir).unwrap();
    assert_eq!(omitted.public_hash, "34b6515c898b99dcaa5f5ebf2855480ebda7af9801f22d20dba7541cc65def11");
    assert_eq!(explicit.public_hash, omitted.public_hash);
}
#[test]
fn solana_parallel_history_pages_are_optional_and_bounded() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    assert!(serde_json::to_value(&cfg.history)
        .unwrap()
        .get("solana_parallel_pages")
        .is_none());
    for (pages, valid) in [
        (0, false),
        (1, true),
        (2, true),
        (4, true),
        (8, true),
        (16, true),
        (32, true),
        (33, false),
    ] {
        cfg.history.solana_parallel_pages = Some(pages);
        assert_eq!(cfg.validate("chain-parser-rust").is_ok(), valid);
    }
}

#[test]
fn solana_history_rpc_read_timeout_is_optional_and_bounded() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    let mut history = serde_json::to_value(&cfg.history).unwrap();
    assert!(history.get("solana_rpc_read_timeout_ms").is_none());
    history["solana_rpc_read_timeout_ms"] = 15_000.into();
    cfg.history = serde_json::from_value(history).unwrap();
    assert!(cfg.validate("chain-parser-rust").is_ok());
    for (timeout, valid) in [(0, false), (1, true), (15_001, false)] {
        cfg.history.solana_rpc_read_timeout_ms = Some(timeout);
        assert_eq!(cfg.validate("chain-parser-rust").is_ok(), valid);
    }
}

#[test]
fn dedicated_history_pacing_requires_separate_hosts_for_every_chain() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    let error = "SOLANA_HISTORY_DEDICATED_RPC_CONFIG";
    assert!(serde_json::to_value(&cfg.history)
        .unwrap()
        .get("solana_dedicated_rpc_pacing")
        .is_none());
    cfg.history.solana_dedicated_rpc_pacing = true;
    cfg.history.enabled = true;
    assert_eq!(cfg.validate("chain-parser-rust").unwrap_err().0, error);

    let chain = &mut cfg.chains[0];
    let key = chain.key.clone();
    chain.rpc_urls = vec!["https://online.example/rpc".into()];
    cfg.history.solana_rpc_urls.insert(
        key.clone(),
        vec!["https://ONLINE.example.:8443/history".into()],
    );
    assert_eq!(cfg.validate("chain-parser-rust").unwrap_err().0, error);
    cfg.history
        .solana_rpc_urls
        .insert(key, vec!["https://archive.example/history".into()]);
    assert!(cfg.validate("chain-parser-rust").is_ok());
    cfg.history.enabled = false;
    assert_eq!(cfg.validate("chain-parser-rust").unwrap_err().0, error);
}

#[test]
fn solana_archive_limits_are_optional_and_bounded() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    let mut history = serde_json::to_value(&cfg.history).unwrap();
    assert!(history.get("solana_archive_max_bytes").is_none());
    assert!(history.get("solana_archive_max_pages").is_none());
    history["solana_archive_max_bytes"] = (128u64 << 20).into();
    history["solana_archive_max_pages"] = 8192.into();
    cfg.history = serde_json::from_value(history).unwrap();
    assert!(cfg.validate("chain-parser-rust").is_ok());
    cfg.history.solana_archive_max_pages = Some(0);
    assert!(cfg.validate("chain-parser-rust").is_err());
    cfg.history.solana_archive_max_pages = Some(65_537);
    assert!(cfg.validate("chain-parser-rust").is_err());
    cfg.history.solana_archive_max_pages = None;
    cfg.history.solana_archive_max_bytes = Some((4 << 30) + 1);
    assert!(cfg.validate("chain-parser-rust").is_err());
    cfg.history.solana_archive_max_bytes = Some(0);
    assert!(cfg.validate("chain-parser-rust").is_err());
}

#[test]
fn solana_history_rpc_routes_require_a_configured_chain_and_distinct_http_urls() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    assert!(serde_json::to_value(&cfg.history)
        .unwrap()
        .get("solana_rpc_urls")
        .is_none());
    let key = cfg.chains[0].key.clone();
    cfg.history.solana_rpc_urls.insert(
        key.clone(),
        vec![
            "http://127.0.0.1:8899/".into(),
            "https://solana.example/rpc".into(),
        ],
    );
    assert!(cfg.validate("chain-parser-rust").is_ok());
    for urls in [
        vec![],
        vec!["file:///tmp/history"],
        vec!["https://user:password@solana.example/rpc"],
        vec!["https://solana.example/rpc#fragment"],
        vec!["https://solana.example", "https://solana.example/"],
    ] {
        cfg.history
            .solana_rpc_urls
            .insert(key.clone(), urls.into_iter().map(String::from).collect());
        assert_eq!(
            cfg.validate("chain-parser-rust").unwrap_err().0,
            "SOLANA_HISTORY_RPC_CONFIG"
        );
    }
    cfg.history.solana_rpc_urls.clear();
    cfg.history
        .solana_rpc_urls
        .insert("solana:other".into(), vec!["https://solana.example".into()]);
    assert_eq!(
        cfg.validate("chain-parser-rust").unwrap_err().0,
        "SOLANA_HISTORY_RPC_CONFIG"
    );
}

#[test]
fn solana_offload_requires_an_explicit_object_store_and_history_worker() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    assert!(serde_json::to_value(&cfg.history)
        .unwrap()
        .get("solana_archive_offload")
        .is_none());
    cfg.history.enabled = true;
    cfg.history.solana_archive_offload = true;
    assert_eq!(
        cfg.validate("chain-parser-rust").unwrap_err().0,
        "SOLANA_HISTORY_ARCHIVE_CONFIG"
    );
    cfg.journal.checkpoint_store = Some(
        serde_json::from_value(serde_json::json!({
            "base_url":"http://127.0.0.1:9001", "allow_plaintext_development":true
        }))
        .unwrap(),
    );
    assert!(cfg.validate("chain-parser-rust").is_ok());
    cfg.history.enabled = false;
    assert_eq!(
        cfg.validate("chain-parser-rust").unwrap_err().0,
        "SOLANA_HISTORY_ARCHIVE_CONFIG"
    );
}
#[test]
fn duplicate_alias_and_env_rejected() {
    for raw in ["a: 1\na: 2\n", "a: &x [1]\nb: *x\n", "a: ${HOME}\n"] {
        assert!(decode_document(raw.as_bytes()).is_err(), "{raw}");
    }
}

#[test]
fn single_file_without_development_credentials() {
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string("../../config/config-test.yaml").unwrap())
            .unwrap();
    value["service"]["mode"] = "rpc".into();
    value["api"].as_object_mut().unwrap().remove("auth_token");
    value.as_object_mut().unwrap().remove("routing");
    value.as_object_mut().unwrap().remove("simulation");
    for chain in value["chains"].as_array_mut().unwrap() {
        chain.as_object_mut().unwrap().remove("fixture_path");
        chain["rpc_urls"] = serde_json::json!(["http://127.0.0.1:8899"]);
    }
    let dir = std::env::temp_dir().join(format!("xone-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config-dev.yaml");
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    let result = load(&path, "chain-parser-rust");
    std::fs::remove_dir_all(dir).unwrap();
    let config = result.unwrap();
    assert!(config.token.is_empty());
}

#[test]
fn explicit_auth_and_removed_debug_config() {
    let mut value: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string("../../config/config-test.yaml").unwrap())
            .unwrap();
    let service = value["service"]["name"].as_str().unwrap().to_owned();
    let dir = std::env::temp_dir().join(format!("xone-auth-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config-test.yaml");
    let write =
        |doc: &serde_json::Value| std::fs::write(&path, serde_json::to_vec(doc).unwrap()).unwrap();
    write(&value);
    let without = load(&path, &service).unwrap();
    value["api"]["auth_token"] = "explicit-business-api-token-123456".into();
    value["journal"]["source_auth_tokens"] =
        serde_json::json!({"http://127.0.0.1:8091":"upstream-only-token-1234567890"});
    write(&value);
    let with = load(&path, &service).unwrap();
    assert_eq!(without.public_hash, with.public_hash);
    assert_eq!(without.economic_hash, with.economic_hash);
    assert_eq!(with.token, "explicit-business-api-token-123456");
    value["service"]["mode"] = "fixture".into();
    write(&value);
    assert!(load(&path, &service).is_err());
    value["service"]["mode"] = "rpc".into();
    value["chains"][0]["fixture_path"] = "sample.json".into();
    write(&value);
    assert!(load(&path, &service).is_err());
    write(&serde_json::json!({"schema_version":1,"release_id":"old","files":[]}));
    assert!(load(&path, &service).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn optional_v3_factory_digest_is_validated_for_every_profile() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    cfg.chains[0].key = "evm:31337".into();
    cfg.chains[0].confirmation_tag = "latest".into();
    cfg.service.name = "chain-parser-go".into();
    cfg.state.engine = "pebble".into();
    cfg.chains[0].owner_service = "chain-parser-go".into();
    let p = serde_json::json!({"id":format!("0x{}","3".repeat(40)),"protocol":"uniswap-v3","token0":format!("0x{}","1".repeat(40)),"token1":format!("0x{}","2".repeat(40)),"fee_numerator":3000,"fee_denominator":1000000,"program_id":"","accounts":[],"v3":{"expected_factory":format!("0x{}","4".repeat(40)),"expected_code_sha256":"a".repeat(64),"tick_word_radius":1,"max_initialized_ticks":32,"max_steps":512}});
    for name in ["uniswap-v3", "pancake-v3"] {
        for digest in [
            String::new(),
            "b".repeat(64),
            "aa".into(),
            "g".repeat(64),
            "B".repeat(64),
        ] {
            let mut value = p.clone();
            value["protocol"] = name.into();
            value["v3"]["expected_factory_code_sha256"] = digest.clone().into();
            cfg.chains[0].pools = vec![serde_json::from_value(value).unwrap()];
            assert_eq!(
                cfg.validate("chain-parser-go").is_ok(),
                digest.is_empty() || digest == "b".repeat(64),
                "{name} digest {digest}"
            );
        }
    }
}

#[test]
fn singleton_configuration_binds_manager_key_and_budget() {
    let mut cfg = load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config;
    cfg.service.name = "chain-parser-go".into();
    cfg.state.engine = "pebble".into();
    cfg.chains[0].key = "evm:31337".into();
    cfg.chains[0].confirmation_tag = "latest".into();
    cfg.chains[0].owner_service = "chain-parser-go".into();
    let file: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/singleton-state.json")).unwrap();
    for p in file["pools"].as_array().unwrap() {
        let s = &p["singleton_cl"];
        let value = serde_json::json!({"id":p["pool_id"],"protocol":p["protocol"],"token0":p["token0"],"token1":p["token1"],"fee_numerator":p["fee_numerator"],"fee_denominator":1000000,"program_id":"","accounts":[],"singleton_cl":{"manager":s["manager"],"expected_manager_code_sha256":s["manager_code_sha256"],"pool_id":s["pool_id"],"lp_fee":s["lp_fee"],"tick_spacing":s["core"]["tick_spacing"],"parameters":s["parameters"],"tick_word_radius":1,"max_initialized_ticks":32,"max_steps":512}});
        cfg.chains[0].pools = vec![serde_json::from_value(value.clone()).unwrap()];
        cfg.validate("chain-parser-go").unwrap();
        let mut wrong = value;
        wrong["singleton_cl"]["pool_id"] = "0xdead".into();
        cfg.chains[0].pools = vec![serde_json::from_value(wrong).unwrap()];
        assert!(cfg.validate("chain-parser-go").is_err());
    }
}
