use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{hash, scope_hash};
use xone_quote_api::Api;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;
#[path = "support/evm_snapshot.rs"]
mod evm_snapshot;

async fn request(api: &Api, url: &str, body: Value) -> Value {
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .uri(url)
                .method(if body.is_null() { "GET" } else { "POST" })
                .header("authorization", format!("Bearer {}", api.config.token))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2 << 20).await.unwrap();
    let result = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{result}");
    result
}

#[tokio::test]
async fn token_policy_is_visible_without_enabling_unmodeled_transfers() {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "token-behavior-regression-credential".into();
    let api = Api::new(cfg).unwrap();
    let mut snapshot = evm_snapshot::snapshot(1);
    snapshot.reference.block.timestamp_ms = snapshot.reference.block.timestamp_ms / 1000 * 1000;
    let template = snapshot.pools[0].clone();
    bound_v2_snapshot::bind(&mut snapshot);
    let mut adapters = [
        snapshot.pools[0].adapter_version.clone(),
        template.adapter_version.clone(),
    ];
    adapters.sort();
    snapshot.reference.adapter_set_hash = hash(&adapters).unwrap();
    let mut expected = json!({});
    for (i, (behavior, capability, reason)) in [
        (
            "fee-on-transfer",
            "simulation-only",
            "EXECUTION_CONTEXT_AND_BALANCE_DELTAS_REQUIRED",
        ),
        (
            "rebasing",
            "simulation-only",
            "EXECUTION_CONTEXT_AND_BALANCE_DELTAS_REQUIRED",
        ),
        ("paused", "blocked", "TOKEN_BEHAVIOR_BLOCKED"),
        ("blacklisted", "blocked", "TOKEN_BEHAVIOR_BLOCKED"),
        ("proxy-upgraded", "unknown", "TOKEN_BEHAVIOR_UNKNOWN"),
        ("unknown", "unknown", "TOKEN_BEHAVIOR_UNKNOWN"),
        ("STANDARD", "unknown", "TOKEN_BEHAVIOR_UNKNOWN"),
    ]
    .into_iter()
    .enumerate()
    {
        let mut pool = template.clone();
        pool.pool_id = format!("0x{:040x}", 100 + i);
        pool.token_behavior = behavior.into();
        pool.reserve1 = "999999999".parse().unwrap();
        expected[&pool.pool_id] = json!({"capability": capability, "reason": reason});
        snapshot.pools.push(pool);
    }
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let options = request(&api, "/v1/quote-options", Value::Null).await;
    let chain = options["chains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["chainKey"] == evm_snapshot::CHAIN)
        .unwrap();
    let pools = chain["pools"].as_array().unwrap();
    assert_eq!(pools.len(), expected.as_object().unwrap().len() + 1);
    for pool in pools {
        let id = pool["poolId"].as_str().unwrap();
        if id == template.pool_id {
            assert_eq!(pool["tokenBehaviorCapability"], "allowed");
            assert_eq!(pool["available"], true);
        } else {
            assert_eq!(pool["tokenBehaviorCapability"], expected[id]["capability"]);
            assert_eq!(pool["available"], false);
            assert_eq!(pool["quoteModes"], json!([]));
            assert_eq!(pool["unavailableReason"], "TOKEN_BEHAVIOR_UNSUPPORTED");
            assert_eq!(pool["execution"]["quote"], false);
            assert_eq!(pool["execution"]["evmPreparation"], false);
        }
    }
    for addressed in [false, true] {
        for exact_out in [false, true] {
            let mut body = json!({"chainKey": evm_snapshot::CHAIN, "sellToken": template.token0,
                "buyToken": template.token1, "slippageBps": 50, "verification": "FAST"});
            if addressed {
                body["caller"] = json!(format!("0x{:040x}", 51));
                body["recipient"] = json!(format!("0x{:040x}", 52));
            }
            let url = if exact_out {
                body["kind"] = json!("EXACT_OUT");
                body["buyAmount"] = json!("181");
                body["maxSellAmount"] = json!("1000");
                "/v1/quote-exact-out"
            } else {
                body["kind"] = json!("EXACT_IN");
                body["sellAmount"] = json!("100");
                "/v1/quote"
            };
            let quote = request(&api, url, body).await;
            assert_eq!(
                quote["grossBuyAmount"],
                if exact_out { "181" } else { "199" }
            );
            let quality = &quote["quality"];
            assert_eq!(quality["candidateScope"], json!([template.pool_id]));
            assert_eq!(quality["tokenBehaviorRestrictions"], expected);
            for id in expected.as_object().unwrap().keys() {
                assert_eq!(quality["excludedPools"][id], "TOKEN_BEHAVIOR_UNSUPPORTED");
            }
        }
    }
}
