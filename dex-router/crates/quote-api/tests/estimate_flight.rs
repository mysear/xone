//! Hold the only blocking thread so every duplicate arrives before pricing starts.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::{sync::mpsc, time::Duration};
use tower::ServiceExt;
use xone_domain::{hash, Record, Snapshot};
use xone_quote_api::Api;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

const TOKEN: &str = "estimate-flight-test-credential";

async fn post(api: &Api, endpoint: &str, body: &Value) -> (StatusCode, Value) {
    let request = Request::post(endpoint)
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = api.handler().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn expect_busy(api: &Api, endpoint: &str, body: &Value) {
    let (status, response) =
        tokio::time::timeout(Duration::from_secs(2), post(api, endpoint, body))
            .await
            .expect("a distinct request must not join the blocked estimate");
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{response}");
    assert_eq!(response["error"], "RATE_LIMITED");
}

async fn check_counts(api: &Api, started: usize, joined: usize) {
    let request = Request::get("/metrics").body(Body::empty()).unwrap();
    let response = api.handler().oneshot(request).await.unwrap();
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    for (name, count) in [("started", started), ("joined", joined)] {
        let expected = format!("xone_quote_estimate_{name}_total {count}");
        assert!(text.lines().any(|line| line == expected), "{expected}");
    }
}

async fn burst(exact_out: bool) {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = TOKEN.into();
    config.config.api.quote_concurrency = 1;
    config.config.api.quote_timeout_ms = 15_000;
    config.config.routing.max_state_age_ms = 315_360_000_000;
    let api = Api::new(config).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools.truncate(1);
    let pool = &mut snapshot.pools[0];
    pool.token0 = format!("0x{:040x}", 31);
    pool.token1 = format!("0x{:040x}", 32);
    pool.reserve0 = "1000".parse().unwrap();
    pool.reserve1 = "1000".parse().unwrap();
    let mut body = json!({
        "chainKey": "evm:31337", "sellToken": pool.token0, "buyToken": pool.token1,
        "verification": "FAST", "slippageBps": 50,
    });
    let (endpoint, amount, objective, before, after) = if exact_out {
        body["kind"] = json!("EXACT_OUT");
        body["maxSellAmount"] = json!("1000");
        (
            "/v1/quote-exact-out",
            "buyAmount",
            "requiredSellAmount",
            "112",
            "53",
        )
    } else {
        body["kind"] = json!("EXACT_IN");
        ("/v1/quote", "sellAmount", "grossBuyAmount", "90", "181")
    };
    body[amount] = json!("100");
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot.clone()).unwrap();
    let original = api.replica.view("evm:31337").unwrap().view_id.clone();

    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = mpsc::channel();
    let blocker = tokio::task::spawn_blocking(move || {
        started.send(()).unwrap();
        gate.recv_timeout(Duration::from_secs(20)).unwrap();
    });
    ready.await.unwrap();
    let mut requests = Vec::new();
    for _ in 0..8 {
        let mut request = Box::pin(post(&api, endpoint, &body));
        assert_eq!(request.as_mut().now_or_never(), None);
        requests.push(request);
    }
    let mut changed = body.clone();
    changed[amount] = json!("101");
    expect_busy(&api, endpoint, &changed).await;
    if exact_out {
        let mut capped = body.clone();
        capped["maxSellAmount"] = json!("80");
        expect_busy(&api, endpoint, &capped).await;
    }

    // A normal forward commit keeps the old snapshot valid, but a new request
    // for the same amount must contend for capacity on the new view.
    snapshot.reference.journal_seq += 1;
    snapshot.reference.block.number_or_slot += 1;
    snapshot.reference.block.parent_hash = snapshot.reference.block.hash.clone();
    snapshot.reference.block.hash = format!("0x{}", "cd".repeat(32));
    snapshot.pools[0].reserve1 = "2000".parse().unwrap();
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica
        .apply(Record {
            kind: "BLOCK_COMMIT".into(),
            record_id: hash(&snapshot.reference).unwrap(),
            payload_hash: hash(&snapshot.pools).unwrap(),
            reference: snapshot.reference,
            pools: snapshot.pools,
            normalized_facts: None,
        })
        .unwrap();
    expect_busy(&api, endpoint, &body).await;
    check_counts(&api, 1, 7).await;
    release.send(()).unwrap();
    blocker.await.unwrap();
    for (status, quote) in futures_util::future::join_all(requests).await {
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(quote["quoteViewId"], original);
        assert_eq!(quote[objective], before);
        assert_eq!(quote["estimateOnly"], true);
        assert!(quote.get("quoteId").is_none());
    }
    let (status, fresh) = post(&api, endpoint, &body).await;
    assert_eq!(status, StatusCode::OK, "{fresh}");
    assert_ne!(fresh["quoteViewId"], original);
    assert_eq!(fresh[objective], after);
    body["caller"] = json!(format!("0x{:040x}", 51));
    body["recipient"] = json!(format!("0x{:040x}", 52));
    let (status, funded) = post(&api, endpoint, &body).await;
    assert_eq!(status, StatusCode::OK, "{funded}");
    assert_eq!(funded["quoteViewId"], fresh["quoteViewId"]);
    assert_eq!(funded[objective], after);
    assert!(funded["quoteId"].is_string());
    check_counts(&api, 2, 7).await;
}

#[test]
fn addressless_bursts_share_one_slot_per_request_and_view() {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            burst(false).await;
            burst(true).await;
        });
}
