use xone_config::*;

fn tenant_document() -> serde_json::Value {
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
    doc["api"]["auth_token"] = "test-administrator-token-123456789".into();
    doc["api"]["tenants"] = serde_json::json!({"desk-a": {
        "auth_token":"test-tenant-credential-123456789",
        "allowed_chains":["evm:31337"],
        "allowed_sources":["fixture"],
        "allowed_modes":["EXACT_IN","EXACT_OUT"],
        "allowed_verifications":["FAST"],
        "quote_requests_per_minute":120,
        "simulation_requests_per_minute":3
    }});
    doc
}

#[test]
fn quote_refresh_is_router_only_and_limited_by_compute_capacity() {
    use serde_json::json;
    let legacy = load("../../config/config-test.yaml", "dex-router").unwrap();
    assert_eq!(legacy.config.api.quote_refresh_concurrency, 0);
    let max = legacy.config.api.quote_concurrency;
    let path = std::env::temp_dir().join(format!("xone-quote-refresh-{}.yaml", std::process::id()));
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
    let mut with_refresh = |value, role: &str| {
        doc["api"]["quote_refresh_concurrency"] = value;
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        load(&path, role)
    };
    let disabled = with_refresh(json!(0), "dex-router").unwrap();
    let enabled = with_refresh(json!(max), "dex-router").unwrap();
    assert_eq!(enabled.config.api.quote_refresh_concurrency, max);
    assert_eq!(disabled.public_hash, legacy.public_hash);
    assert_ne!(enabled.public_hash, legacy.public_hash);
    assert_eq!(enabled.economic_hash, legacy.economic_hash);
    assert_eq!(
        with_refresh(json!(max + 1), "dex-router").err().unwrap().0,
        "CONFIG_CONSTRAINT_VIOLATION"
    );
    for invalid in [json!(null), json!(-1), json!(1.5), json!("1"), json!(true)] {
        assert!(with_refresh(invalid, "dex-router").is_err());
    }
    assert_eq!(
        with_refresh(json!(0), "chain-parser-rust").err().unwrap().0,
        "CONFIG_SCHEMA_MISMATCH"
    );
    std::fs::remove_file(path).unwrap();
}

#[test]
fn quote_queue_limits_are_paired_and_reserve_half_the_deadline() {
    let mut cfg = load("../../config/config-test.yaml", "dex-router").unwrap().config;
    cfg.api.quote_timeout_ms = 1001;
    for (capacity, wait, valid) in [
        (0, 0, true),
        (0, 1, false),
        (1, 0, false),
        (1, 1, true),
        (1024, 500, true),
        (1025, 500, false),
        (1, 501, false),
        (1, u64::MAX, false),
    ] {
        cfg.api.quote_queue_capacity = capacity;
        cfg.api.quote_queue_wait_ms = wait;
        let result = cfg.validate("dex-router");
        if valid {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().0, "CONFIG_CONSTRAINT_VIOLATION");
        }
    }
}

#[test]
fn quote_queue_defaults_preserve_legacy_hashes_and_only_admission_changes() {
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
    let legacy = load("../../config/config-test.yaml", "dex-router").unwrap();
    assert_eq!(serde_json::to_value(&legacy.config.api).unwrap(), doc["api"]);
    assert_eq!(legacy.public_hash, xone_domain::hash(&doc).unwrap());
    let policy = serde_json::json!({
        "routing": doc["routing"], "simulation": doc["simulation"], "chains": doc["chains"],
        "api": {"quote_timeout_ms": doc["api"]["quote_timeout_ms"]}
    });
    assert_eq!(legacy.economic_hash, xone_domain::hash(&policy).unwrap());

    let path = std::env::temp_dir().join(format!("xone-quote-queue-{}.yaml", std::process::id()));
    let mut with_queue = |capacity: usize, wait: u64| {
        doc["api"]["quote_queue_capacity"] = capacity.into();
        doc["api"]["quote_queue_wait_ms"] = wait.into();
        std::fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        load(&path, "dex-router").unwrap()
    };
    let disabled = with_queue(0, 0);
    let enabled = with_queue(32, 500);
    std::fs::remove_file(path).unwrap();
    assert_eq!(disabled.public_hash, legacy.public_hash);
    assert_eq!(disabled.economic_hash, legacy.economic_hash);
    assert_ne!(enabled.public_hash, legacy.public_hash);
    assert_eq!(enabled.economic_hash, legacy.economic_hash);
}

#[test]
fn quote_mode_limits_fit_the_parent_allowance() {
    use serde_json::json;
    let mut doc = tenant_document();
    let key = "quote_mode_requests_per_minute";
    doc["api"][key] = json!({"fast": 90, "verified":30});
    doc["api"]["tenants"]["desk-a"][key] = json!({"fast": 40, "verified":20});
    let load = |doc| serde_json::from_value::<Config>(doc).unwrap().validate("dex-router");
    load(doc.clone()).unwrap();
    for invalid in [
        json!({"fast":90,"verified":31}),
        json!({"fast":0,"verified":30}),
        json!({"fast":1,"verified":u64::MAX}),
    ] {
        let mut bad = doc.clone();
        bad["api"][key] = invalid.clone();
        assert_eq!(load(bad).unwrap_err().0, "QUOTE_MODE_LIMIT_INVALID");
        let mut bad = doc.clone();
        bad["api"]["tenants"]["desk-a"][key] = invalid;
        assert_eq!(load(bad).unwrap_err().0, "TENANT_POLICY_INVALID");
    }
    doc["api"][key] = json!({"verified":1});
    assert!(serde_json::from_value::<Config>(doc).is_err());
}

#[test]
fn tenant_identity_covers_policy_but_excludes_credentials() {
    let mut doc = tenant_document();
    let dir = std::env::temp_dir().join(format!("xone-tenant-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config-test.yaml");
    let snapshot = |doc: &serde_json::Value| {
        std::fs::write(&path, serde_json::to_vec(doc).unwrap()).unwrap();
        load(&path, "dex-router").unwrap()
    };
    let first = snapshot(&doc);
    let tenant = &first.config.api.tenants["desk-a"];
    assert_eq!(tenant.allowed_liquidity_sources, ["local-amm"]);
    assert!(!format!("{tenant:?}").contains(&tenant.auth_token));
    doc["api"]["tenants"]["desk-a"]["auth_token"] = "test-rotated-credential-123456789".into();
    let rotated = snapshot(&doc);
    assert_ne!(
        rotated.config.api.tenants["desk-a"].auth_token,
        tenant.auth_token
    );
    assert_eq!(rotated.public_hash, first.public_hash);
    assert_eq!(rotated.economic_hash, first.economic_hash);
    doc["api"]["tenants"]["desk-a"]["allowed_liquidity_sources"] = serde_json::json!(["local-amm"]);
    assert_eq!(snapshot(&doc).public_hash, first.public_hash);
    doc["api"]["tenants"]["desk-a"]["quote_requests_per_minute"] = 121.into();
    let adjusted = snapshot(&doc);
    assert_ne!(adjusted.public_hash, first.public_hash);
    assert_eq!(adjusted.economic_hash, first.economic_hash);
    doc["api"]["quote_timeout_ms"] = (adjusted.config.api.quote_timeout_ms + 1).into();
    assert_ne!(snapshot(&doc).economic_hash, adjusted.economic_hash);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn tenant_scopes_and_credentials_are_validated_on_load() {
    use serde_json::json;
    let doc = tenant_document();
    let rejected = |doc| {
        let config: Config = serde_json::from_value(doc).unwrap();
        assert_eq!(
            config.validate("dex-router").unwrap_err().0,
            "TENANT_POLICY_INVALID"
        );
    };
    for (field, value) in [
        ("auth_token", json!("short")),
        (
            "auth_token",
            json!("test-tenant-credential-with whitespace"),
        ),
        ("auth_token", doc["api"]["auth_token"].clone()),
        ("allowed_chains", json!(["evm:1"])),
        ("allowed_chains", json!(["evm:31337", "evm:31337"])),
        ("allowed_sources", json!([])),
        ("allowed_sources", json!(["bad source"])),
        (
            "allowed_liquidity_sources",
            json!(["local-amm", "local-amm"]),
        ),
        ("allowed_modes", json!(["EXACT"])),
        ("allowed_verifications", json!(["INDICATIVE"])),
        ("quote_requests_per_minute", json!(0)),
        ("simulation_requests_per_minute", json!(0)),
    ] {
        let mut bad = doc.clone();
        bad["api"]["tenants"]["desk-a"][field] = value;
        rejected(bad);
    }
    let mut anonymous = doc.clone();
    anonymous["api"]["auth_token"] = "".into();
    rejected(anonymous);
    let mut duplicate = doc.clone();
    duplicate["api"]["tenants"]["desk-b"] = doc["api"]["tenants"]["desk-a"].clone();
    rejected(duplicate);
    let mut collision = doc.clone();
    collision["journal"]["source_auth_tokens"] =
        json!({"http://127.0.0.1:8091":doc["api"]["tenants"]["desk-a"]["auth_token"]});
    rejected(collision);
}

#[test]
fn single_file_is_explicit_and_head_first() {
    let cfg = load("../../config/config-test.yaml", "dex-router").unwrap();
    assert_eq!(cfg.config.startup.mode, "HEAD_FIRST");
    assert!(!cfg.public_hash.is_empty());
}
#[test]
fn duplicate_alias_and_env_rejected() {
    for raw in ["a: 1\na: 2\n", "a: &x [1]\nb: *x\n", "a: ${HOME}\n"] {
        assert!(decode_document(raw.as_bytes()).is_err(), "{raw}");
    }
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
fn multi_route_split_limits_are_checked_without_relaxing_other_budgets() {
    let cfg = load("../../config/config-test.yaml", "dex-router").unwrap();
    let dir = std::env::temp_dir().join(format!("xone-multi-split-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config-test.yaml");
    let mut value = serde_json::to_value(&cfg.config).unwrap();
    for count in [1, 2, 3, 4, 8, 0, 9] {
        value["routing"]["max_splits"] = serde_json::json!(count);
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(load(&path, "dex-router").is_ok(), (1..=8).contains(&count));
    }
    std::fs::remove_dir_all(dir).unwrap();
}
