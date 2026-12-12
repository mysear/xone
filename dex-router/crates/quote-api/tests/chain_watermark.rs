use axum::{body::Body, http::Request, http::StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{hash, Record, Snapshot};
use xone_quote_api::Api;

const CHAIN: &str = "evm:31337";
const SECOND: &str = "evm:31338";
const TOKEN: &str = "local-chain-watermark";

fn api() -> Api {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = TOKEN.into();
    cfg.config.api.quote_timeout_ms = 30;
    let mut second = cfg.config.chains[0].clone();
    second.key = SECOND.into();
    cfg.config.chains.push(second);
    Api::new(cfg).unwrap()
}

fn baseline() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
}

fn request(chain: &str, out: bool, addressed: bool, unified: bool) -> (&'static str, Value) {
    let mut body = json!({
        "chainKey": chain, "verification": "FAST", "slippageBps": 50,
        "sellToken": "0x1111111111111111111111111111111111111111",
        "buyToken": "0x2222222222222222222222222222222222222222",
    });
    if addressed {
        body["caller"] = json!("0x3333333333333333333333333333333333333333");
        body["recipient"] = json!("0x4444444444444444444444444444444444444444");
    }
    body[if unified { "mode" } else { "kind" }] = json!(if out { "EXACT_OUT" } else { "EXACT_IN" });
    let legacy = if out {
        body["buyAmount"] = json!("100");
        body["maxSellAmount"] = json!("200");
        "/v1/quote-exact-out"
    } else {
        body["sellAmount"] = json!("100");
        "/v1/quote"
    };
    (if unified { "/v1/quotes" } else { legacy }, body)
}

async fn post(api: &Api, path: &str, body: Value, token: &str) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = api.handler().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn assert_unavailable(api: &Api, chain: &str, code: &str, watermark: Value) {
    let expected = json!({"error": code, "chainKey": chain, "stateWatermark": watermark});
    for out in [false, true] {
        for (addressed, unified) in [(false, false), (true, false), (true, true)] {
            let (path, body) = request(chain, out, addressed, unified);
            let (status, result) = post(api, path, body, TOKEN).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {result}");
            assert_eq!(result, expected, "{path}");
        }
    }
}

#[tokio::test]
async fn quotes_report_published_head_not_staged_barrier_or_another_chain() {
    let api = api();
    let mut next = baseline();
    next.reference.journal_seq = 9_007_199_254_740_993;
    api.replica.install_baseline(next.clone()).unwrap();
    assert_unavailable(&api, SECOND, "CHAIN_NOT_READY", Value::Null).await;
    assert_unavailable(&api, "evm:99999", "CHAIN_NOT_READY", Value::Null).await;

    let published = json!({
        "numberOrSlot":"100", "blockHash":next.reference.block.hash,
        "timestampMs":"1793577600000", "journalSeq":"9007199254740993",
        "canonicalEpoch":"1", "onlineGeneration":"1",
    });
    next.reference.canonical_epoch += 1;
    next.reference.journal_seq += 1;
    api.replica
        .apply(Record {
            kind: "REORG_BEGIN".into(),
            record_id: hash(&next.reference).unwrap(),
            payload_hash: hash(&next.pools).unwrap(),
            reference: next.reference,
            pools: next.pools,
            normalized_facts: None,
        })
        .unwrap();
    assert!(api.replica.reorg_pending(CHAIN).unwrap());
    assert_unavailable(&api, CHAIN, "CHAIN_NOT_READY", published).await;

    let (path, body) = request(CHAIN, false, true, true);
    assert_eq!(
        post(&api, path, body, "wrong").await,
        (StatusCode::UNAUTHORIZED, json!({"error":"UNAUTHORIZED"}))
    );
}

#[tokio::test]
async fn expired_head_has_diagnostic_metadata_only_after_waiting() {
    let api = api();
    let mut expired = baseline();
    expired.reference.block.timestamp_ms = 1;
    let published = json!({
        "numberOrSlot":"100", "blockHash":expired.reference.block.hash,
        "timestampMs":"1", "journalSeq":"1", "canonicalEpoch":"1", "onlineGeneration":"1",
    });
    api.replica.install_baseline(expired).unwrap();
    assert_unavailable(&api, CHAIN, "STATE_TOO_OLD", published).await;
}
