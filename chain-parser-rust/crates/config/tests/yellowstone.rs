use serde_json::json;
use xone_config::Config;
fn configured() -> serde_json::Value {
    let value: serde_yaml::Value =
        serde_yaml::from_str(include_str!("../../../config/config-test.yaml")).unwrap();
    {
        let mut v = serde_json::to_value(value).unwrap();
        v["chains"][0]["confirmation_tag"] = json!("finalized");
        v
    }
}
fn stream() -> serde_json::Value {
    json!({"endpoint":"http://127.0.0.1:10000","source_id":"self-hosted-geyser",
        "proto_commit":"10f0af69d150637d8e3eaaf83b179d640988dd3c",
        "allow_loopback_plaintext":true,"connect_timeout_ms":1000,"idle_timeout_ms":2000,
        "wal_ack_timeout_ms":1000,"reconnect_delay_ms":10,"max_frame_bytes":1048576,
        "max_wal_bytes":8388608,"max_wal_records":1000,"max_replay_records":100,
        "max_replay_slots":32,"max_stream_bytes":8388608,"max_stream_slots":32,
        "max_stream_updates":1024,"max_manifest_bytes":1048576,"max_catalog_pools":16,
        "manifest_directory":"bank-manifests","catalog_file":"admitted-catalog.json"})
}
#[test]
fn stream_owner_rejects_rpc_baseline_attempt_budget() {
    let mut v = configured();
    let chain = v["chains"][0]["key"].as_str().unwrap().to_owned();
    v["yellowstone"] = json!({chain:stream()});
    v["chains"][0]["baseline_attempt_budget_ms"] = json!(500);
    let config: Config = serde_json::from_value(v).unwrap();
    assert_eq!(
        config.validate("chain-parser-rust").unwrap_err().0,
        "CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID"
    );
}

#[test]
fn normal_config_consumes_public_yellowstone_without_token() {
    let mut v = configured();
    let chain = v["chains"][0]["key"].as_str().unwrap().to_owned();
    v["yellowstone"] = json!({chain:stream()});
    let config: Config = serde_json::from_value(v).expect("normal Config must consume Yellowstone");
    config.validate("chain-parser-rust").unwrap();
}

#[test]
fn shared_reclamation_requires_two_separate_source_directories() {
    let mut value = configured();
    let chain = value["chains"][0]["key"].as_str().unwrap().to_owned();
    let mut source = stream();
    source["shared_reclamation"] = json!(true);
    value["yellowstone"] = json!({chain.clone():source});
    let validate = |value| serde_json::from_value::<Config>(value).unwrap().validate("chain-parser-rust");
    assert!(validate(value.clone()).is_err());

    value["yellowstone"][&chain]["failover_sources"] = json!([{
        "endpoint": "http://127.0.0.1:10001",
        "source_id": "backup-geyser",
        "allow_loopback_plaintext": true,
        "manifest_directory": "bank-manifests",
    }]);
    assert!(validate(value.clone()).is_err());

    value["yellowstone"][&chain]["failover_sources"][0]["manifest_directory"] = json!("backup-bank-manifests");
    validate(value).unwrap();
}

#[test]
fn normal_yellowstone_rejects_wrong_pin_missing_and_unbounded_budgets() {
    for (field, replacement) in [
        ("proto_commit", json!("main")),
        ("max_replay_records", json!(0)),
        ("max_wal_bytes", json!(0)),
        ("max_stream_slots", json!(0)),
    ] {
        let mut v = configured();
        let chain = v["chains"][0]["key"].as_str().unwrap().to_owned();
        let mut source = stream();
        source[field] = replacement;
        v["yellowstone"] = json!({chain:source});
        if let Ok(config) = serde_json::from_value::<Config>(v) {
            assert!(config.validate("chain-parser-rust").is_err(), "{field}");
        }
    }
    let mut source = stream();
    source.as_object_mut().unwrap().remove("max_frame_bytes");
    let mut v = configured();
    let chain = v["chains"][0]["key"].as_str().unwrap().to_owned();
    v["yellowstone"] = json!({chain:source});
    assert!(serde_json::from_value::<Config>(v).is_err());
}

#[test]
fn normal_yellowstone_rejects_malformed_endpoint_before_state_open() {
    for endpoint in [
        "https://",
        "https://example.org/path",
        "https://example.org:70000",
        "https://example.org/extra/",
    ] {
        let mut v = configured();
        let chain = v["chains"][0]["key"].as_str().unwrap().to_owned();
        let mut s = stream();
        s["endpoint"] = json!(endpoint);
        v["yellowstone"] = json!({chain:s});
        let config: Config = serde_json::from_value(v).unwrap();
        assert!(config.validate("chain-parser-rust").is_err(), "{endpoint}");
    }
}

#[test]
fn independent_archive_budget_is_optional_bounded_and_consumed() {
    let mut v = configured();
    let chain = v["chains"][0]["key"].as_str().unwrap().to_owned();
    let mut source = stream();
    source["archive_retention"] = json!({"max_segments":8,"max_bytes":67108864u64});
    v["yellowstone"] = json!({chain.clone():source});
    let config: Config = serde_json::from_value(v.clone()).unwrap();
    config.validate("chain-parser-rust").unwrap();
    assert_eq!(
        config
            .yellowstone
            .values()
            .next()
            .unwrap()
            .archive_retention
            .as_ref()
            .unwrap()
            .max_bytes,
        67108864
    );
    v["yellowstone"][&chain]["archive_retention"]["max_segments"] = json!(0);
    assert!(serde_json::from_value::<Config>(v)
        .unwrap()
        .validate("chain-parser-rust")
        .is_err());
}

const MAINNET: &str = "solana:mainnet-beta";
const WITNESS_INDEPENDENCE: &str = "YELLOWSTONE_FINALIZED_WITNESS_INDEPENDENCE";

fn mainnet_config() -> Config {
    let mut config = configured();
    config["chains"][0]["key"] = json!(MAINNET);
    config["chains"][0]["rpc_urls"] = json!(["https://rpc.owner.example"]);
    let mut source = stream();
    source["endpoint"] = json!("https://geyser.owner.example:10000");
    source["failover_sources"] = json!([{
        "endpoint": "https://geyser.backup.example:10000",
        "source_id": "backup-geyser",
        "allow_loopback_plaintext": false,
        "manifest_directory": "backup-bank-manifests"
    }]);
    config["yellowstone"] = json!({MAINNET:source});
    serde_json::from_value(config).unwrap()
}

fn set_mainnet_witnesses(config: &mut Config, endpoints: &[&str]) {
    config
        .yellowstone
        .get_mut(MAINNET)
        .unwrap()
        .finalized_witness_rpc_urls = endpoints.iter().map(|endpoint| (*endpoint).into()).collect();
}

#[test]
fn mainnet_finalized_witness_rejects_online_hosts_regardless_of_port() {
    for host in [
        "https://GEYSER.owner.example.:8899",
        "https://geyser.backup.example:8899",
        "https://rpc.owner.example:8899",
    ] {
        let mut config = mainnet_config();
        set_mainnet_witnesses(&mut config, &[host]);
        assert_eq!(
            config.validate("chain-parser-rust").unwrap_err().0,
            WITNESS_INDEPENDENCE,
            "{host}"
        );
    }
    let mut config = mainnet_config();
    config.chains[0].rpc_urls = vec!["https://192.0.2.10".into()];
    set_mainnet_witnesses(&mut config, &["https://[::ffff:c000:20a]:8899"]);
    assert_eq!(
        config.validate("chain-parser-rust").unwrap_err().0,
        WITNESS_INDEPENDENCE
    );
}

#[test]
fn mainnet_finalized_witness_rejects_local_addresses() {
    for host in [
        "http://127.0.0.1:8899",
        "https://localhost.:8899",
        "https://rpc.localhost:8899",
        "https://127.1:8899",
        "https://[::ffff:127.0.0.2]:8899",
        "https://[::1]:8899",
        "https://0.0.0.0:8899",
        "https://[::]:8899",
    ] {
        let mut config = mainnet_config();
        set_mainnet_witnesses(&mut config, &[host]);
        assert_eq!(
            config.validate("chain-parser-rust").unwrap_err().0,
            WITNESS_INDEPENDENCE,
            "{host}"
        );
    }
}

#[test]
fn mainnet_finalized_witness_checks_known_online_operator_aliases() {
    let mut config = mainnet_config();
    set_mainnet_witnesses(
        &mut config,
        &["https://solana.alchemy.com", "https://solana-mainnet.blastapi.io"],
    );
    config.validate("chain-parser-rust").unwrap();
    config.chains[0].rpc_urls = vec!["https://solana-mainnet.blastapi.io".into()];
    assert_eq!(
        config.validate("chain-parser-rust").unwrap_err().0,
        WITNESS_INDEPENDENCE
    );
    set_mainnet_witnesses(&mut config, &["https://solana.alchemy.com"]);
    assert_eq!(
        config.validate("chain-parser-rust").unwrap_err().0,
        WITNESS_INDEPENDENCE
    );
}

#[test]
fn mainnet_finalized_witness_accepts_independent_hosts_and_remains_optional() {
    let mut config = mainnet_config();
    config.chains[0].rpc_urls = vec!["https://solana.alchemy.com".into()];
    set_mainnet_witnesses(
        &mut config,
        &["https://rpc.notalchemy.com/token", "https://rpc.witness.example"],
    );
    config.validate("chain-parser-rust").unwrap();
    set_mainnet_witnesses(&mut config, &[]);
    config.validate("chain-parser-rust").unwrap();
}

#[test]
fn localnet_finalized_witness_can_share_loopback_with_owner_on_another_port() {
    let mut config = configured();
    let chain = config["chains"][0]["key"].as_str().unwrap().to_owned();
    let mut source = stream();
    source["finalized_witness_rpc_urls"] = json!(["http://127.0.0.1:18899"]);
    config["yellowstone"] = json!({chain:source});
    serde_json::from_value::<Config>(config)
        .unwrap()
        .validate("chain-parser-rust")
        .unwrap();
}
