//! In-process HTTP capture for integration/tools/acceptance/projector_replay.py.
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, path::PathBuf};
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, Snapshot};
use xone_quote_api::Api;

async fn http(api: &Api, path: &str, body: Option<&Value>) -> Value {
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .method(if body.is_some() { "POST" } else { "GET" })
                .uri(path)
                .header("authorization", format!("Bearer {}", api.config.token))
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16 << 20).await.unwrap();
    let result = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, 200, "{path}: {result}");
    result
}

#[tokio::test]
#[ignore = "requires the projector replay fixture directory"]
async fn capture_projector_inputs() {
    let dir = PathBuf::from(std::env::var_os("XONE_PROJECTOR_REPLAY").unwrap());
    let sources: Vec<Value> =
        serde_json::from_slice(&fs::read(dir.join("sources.json")).unwrap()).unwrap();
    assert_eq!(sources.len(), 13);
    for source in sources {
        let name = source["name"].as_str().unwrap();
        assert!(name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        eprintln!("Capturing {name}");
        let mut snapshot: Snapshot = serde_json::from_value(source["snapshot"].clone()).unwrap();
        snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
        snapshot.reference.adapter_set_hash = hash(
            &snapshot
                .pools
                .iter()
                .map(|pool| &pool.adapter_version)
                .collect::<BTreeSet<_>>(),
        )
        .unwrap();
        let mut config = xone_config::load(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
            "dex-router",
        )
        .unwrap();
        config.token = "projector-local-http-regression".into();
        let cfg = &mut config.config;
        cfg.chains[1].key = "solana:mainnet-beta".into();
        cfg.api.quote_timeout_ms = 30000;
        cfg.routing.quote_ttl_ms = 60000;
        cfg.routing.max_splits = if name == "exact-out" { 3 } else { 1 };
        cfg.routing.split_parts = 4;
        cfg.routing.max_allocation_evaluations = Some(128);
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(snapshot.clone()).unwrap();
        let request = &source["request"];
        let path = if request["kind"] == "EXACT_OUT" {
            "/v1/quote-exact-out"
        } else {
            "/v1/quote"
        };
        let quote = http(&api, path, Some(request)).await;
        assert_eq!(
            quote["executionBindingHash"],
            hash(&quote["executionBinding"]).unwrap()
        );
        let id = quote["quoteId"].as_str().unwrap();
        let evidence = http(&api, &format!("/internal/quotes/{id}/evidence"), None).await;
        assert_eq!(evidence["snapshot_valid"], true);
        assert_eq!(evidence["expired"], false);
        assert_eq!(evidence["quote"], quote);
        let record = json!({
            "case_index":source["case_index"], "snapshot":snapshot, "request":request,
            "quote":quote, "execution_plan":evidence["execution_plan"]
        });
        let input = json!({"schema_version":1, "records":[record]});
        serde_json::to_writer(
            fs::File::create_new(dir.join(format!("{name}.json"))).unwrap(),
            &input,
        )
        .unwrap();
    }
}
