use serde_json::{json, Value};
use xone_config::{load, ConfigSnapshot};
use xone_quote_api::Api;

const TEMPLATE: &str = include_str!("../../../config/config-test.yaml");

fn read_config(doc: &Value) -> xone_domain::Result<ConfigSnapshot> {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("config-test.yaml");
    std::fs::write(&path, serde_json::to_vec(doc).unwrap()).unwrap();
    load(path, "dex-router")
}

#[test]
fn router_requires_complete_consistent_view_limits() {
    let base: Value = serde_json::from_str(TEMPLATE).unwrap();
    let mut doc = base.clone();
    doc["api"]
        .as_object_mut()
        .unwrap()
        .remove("quote_view_budget");
    assert_eq!(
        read_config(&doc).err().unwrap().0,
        "QUOTE_VIEW_BUDGET_REQUIRED"
    );
    for (key, value) in [
        ("per_chain_views", json!(0)),
        ("total_views", json!(0)),
        ("per_chain_bytes", json!(0)),
        ("total_bytes", json!(0)),
        ("per_chain_views", json!(129)),
        ("per_chain_bytes", json!(2147483649u64)),
        ("total_views", json!(-1)),
        ("unused", json!(1)),
    ] {
        let mut doc = base.clone();
        doc["api"]["quote_view_budget"][key] = value;
        assert!(read_config(&doc).is_err(), "{key}");
    }
    let mut doc = base;
    doc["api"]["quote_view_budget"]
        .as_object_mut()
        .unwrap()
        .remove("total_views");
    assert!(read_config(&doc).is_err());
}

#[tokio::test]
async fn router_startup_enforces_file_budget_without_changing_economic_policy() {
    let mut doc: Value = serde_json::from_str(TEMPLATE).unwrap();
    let normal = read_config(&doc).unwrap();
    doc["api"]["quote_view_budget"] = json!({
        "per_chain_views": 1, "total_views": 1,
        "per_chain_bytes": 1, "total_bytes": 1,
    });
    let limited = read_config(&doc).unwrap();
    assert_ne!(limited.public_hash, normal.public_hash);
    assert_eq!(limited.economic_hash, normal.economic_hash);
    for (cfg, reject) in [(normal, false), (limited, true)] {
        let api = Api::new(cfg).unwrap();
        let snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        let result = api.replica.quote_view("evm:31337");
        if reject {
            assert_eq!(result.err().unwrap().0, "QUOTE_VIEW_BUDGET_EXHAUSTED");
        } else {
            result.unwrap();
        }
    }
}
