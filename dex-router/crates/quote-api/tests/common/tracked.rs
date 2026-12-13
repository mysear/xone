//! Recover the work list without supplying any transaction or binding hashes.
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc};
use tower::ServiceExt;
use xone_quote_api::Api;

pub fn reopen(api: &Api, path: &Path, genesis: &str, primary: &str, witness: &str) -> Api {
    let mut cfg = (*api.config).clone();
    cfg.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
    let mut fresh = Api::new(cfg).unwrap();
    let cfg = &mut Arc::make_mut(&mut fresh.config).config;
    cfg.chains[0].genesis_hash = genesis.into();
    cfg.chains[0].rpc_urls = vec![primary.into()];
    match cfg.chains[0].key.as_str() {
        "evm:8453" => cfg.api.base_receipt_witness_rpc = witness.into(),
        "evm:43114" => cfg.api.lfj_receipt_witness_rpc = witness.into(),
        _ => unreachable!(),
    }
    fresh
}

pub fn assert_private(value: &Value) {
    let raw = value.to_string();
    for private in [
        "binding",
        "signedTransaction",
        "transaction",
        "data",
        "settlement",
        "fees",
        "caller",
        "recipient",
    ] {
        assert!(!raw.contains(&format!("\"{private}\"")));
    }
}

pub async fn request(api: &Api, token: &str, body: Value, expected: u16) -> Value {
    let response = api
        .handler()
        .oneshot(
            Request::post("/v1/transactions/evm/tracked")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let data = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let value: Value = serde_json::from_slice(&data).unwrap();
    assert_private(&value);
    assert_eq!(status, expected, "{}", value["error"]);
    value
}

pub async fn page(api: &Api, params: Value) -> Value {
    let chain = &api.config.config.chains[0].key;
    let mut body = params;
    body["chainKey"] = json!(chain);
    let page = request(api, &api.config.token, body, 200).await;
    assert_eq!(page["chainKey"], *chain);
    assert!(page["stopped"].is_null());
    assert!(page["items"].is_array());
    page
}

pub async fn registered(api: &Api, tenant: &str, expected: &[(String, &Value)]) {
    let chain = &api.config.config.chains[0].key;
    let before = super::saved(api);
    let denied = request(api, tenant, json!({"chainKey":chain,"refresh":true}), 403).await;
    assert_eq!(denied["error"], "TENANT_POLICY_DENIED");
    for invalid in [
        json!({}),
        json!({"chainKey":chain,"limit":0}),
        json!({"chainKey":chain,"limit":17}),
        json!({"chainKey":chain,"after":"0x01"}),
        json!({"chainKey":chain,"unknown":true}),
    ] {
        let error = request(api, &api.config.token, invalid, 400).await;
        assert_eq!(error["error"], "INVALID_RECEIPT_REQUEST");
    }
    let mut body = json!({"limit":2});
    for (i, batch) in expected.chunks(2).enumerate() {
        let response = page(api, body.clone()).await;
        let items = response["items"].as_array().unwrap();
        assert_eq!(items.len(), batch.len());
        for (item, (hash, build)) in items.iter().zip(batch) {
            assert_eq!(item["transactionHash"], *hash);
            assert_eq!(item["bindingHash"], build["bindingHash"]);
            assert_eq!(item["quoteId"], build["quoteId"]);
            assert_eq!(item["status"], "REGISTERED");
            assert_eq!(item["revision"], 0);
            assert_eq!(item["reorganizations"], 0);
            assert!(item["refresh"].is_null());
        }
        if (i + 1) * 2 < expected.len() {
            assert_eq!(response["nextAfter"], batch.last().unwrap().0);
            body["after"] = response["nextAfter"].clone();
        } else {
            assert!(response["nextAfter"].is_null());
        }
    }
    assert!(super::saved(api) == before);
}
