//! Hold all pricing work behind a barrier while exercising the funded HTTP routes.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use futures_util::FutureExt;
use serde_json::{json, Value};
use std::{sync::mpsc, time::Duration};
use tower::ServiceExt;
use xone_domain::Snapshot;
use xone_quote_api::Api;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

const TOKEN: &str = "quote-flight-test-credential";

async fn post(api: &Api, exact_out: bool, amount: &str) -> (StatusCode, Value) {
    let mut body = json!({
        "chainKey": "evm:31337", "sellToken": format!("0x{:040x}", 31),
        "buyToken": format!("0x{:040x}", 32), "verification": "FAST", "slippageBps": 50,
        "caller": format!("0x{:040x}", 51), "recipient": format!("0x{:040x}", 52),
    });
    let endpoint = if exact_out {
        body["kind"] = json!("EXACT_OUT");
        body["buyAmount"] = json!(amount);
        body["maxSellAmount"] = json!("1000");
        "/v1/quote-exact-out"
    } else {
        body["kind"] = json!("EXACT_IN");
        body["sellAmount"] = json!(amount);
        "/v1/quote"
    };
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

async fn quote(api: &Api, exact_out: bool, amount: &str) -> Value {
    let (status, response) = post(api, exact_out, amount).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert!(response["quoteId"].is_string());
    response
}

async fn exercise(blocked_exact_out: bool, two_slots: bool) {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = TOKEN.into();
    // The multi-chain limiter reserves one slot for other chains above concurrency one.
    config.config.api.quote_concurrency = if two_slots { 3 } else { 1 };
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
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();

    let sell = quote(&api, false, "100").await;
    let buy = quote(&api, true, "100").await;
    assert_eq!(sell["grossBuyAmount"], "90");
    assert_eq!(buy["requiredSellAmount"], "112");
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = mpsc::channel();
    let blocker = tokio::task::spawn_blocking(move || {
        started.send(()).unwrap();
        if let Err(mpsc::RecvTimeoutError::Timeout) = gate.recv_timeout(Duration::from_secs(20)) {
            panic!("pricing barrier was not released");
        }
    });
    ready.await.unwrap();
    let mut pairs = Vec::new();
    for mode in [blocked_exact_out, !blocked_exact_out] {
        let mut first = Box::pin(quote(&api, mode, "101"));
        let mut duplicate = Box::pin(quote(&api, mode, "101"));
        assert!(first.as_mut().now_or_never().is_none());
        assert!(duplicate.as_mut().now_or_never().is_none());
        pairs.push((mode, first, duplicate));
        if !two_slots {
            break;
        }
    }

    // Neither a cache hit nor an overload decision needs to await the worker.
    for (mode, cached) in [(false, &sell), (true, &buy)] {
        let hit = tokio::time::timeout(Duration::from_secs(2), quote(&api, mode, "100"))
            .await
            .expect("unrelated pricing blocked a cached quote");
        assert_eq!(hit["quoteId"], cached["quoteId"]);
        assert_eq!(hit["validity"], cached["validity"]);
        let (status, body) = tokio::time::timeout(Duration::from_secs(2), post(&api, mode, "102"))
            .await
            .expect("a different key waited despite exhausted capacity");
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["error"], "RATE_LIMITED");
    }
    release.send(()).unwrap();
    blocker.await.unwrap();
    for (mode, first, duplicate) in pairs {
        let (a, b) = tokio::join!(first, duplicate);
        assert_eq!(a["quoteId"], b["quoteId"]);
        assert_eq!(a["planHash"], b["planHash"]);
        if mode {
            assert_ne!(a["quoteId"], buy["quoteId"]);
            assert_eq!(a["requiredSellAmount"], "113");
        } else {
            assert_ne!(a["quoteId"], sell["quoteId"]);
            assert_eq!(a["grossBuyAmount"], "91");
        }
    }
}

#[test]
fn funded_quotes_wait_only_for_the_same_request() {
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            exercise(false, false).await;
            exercise(true, false).await;
            exercise(false, true).await;
        });
}
