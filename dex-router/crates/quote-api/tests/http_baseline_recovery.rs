use axum::{routing::get, Json, Router};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::{sleep, timeout, Instant},
};

const POLL: Duration = Duration::from_millis(1600);
const TOKEN: &str = "http-baseline-recovery-local-test";
type Reply = oneshot::Sender<(StatusCode, Json<Value>)>;

async fn next_request(requests: &mut mpsc::UnboundedReceiver<Reply>) -> Reply {
    timeout(POLL * 2, requests.recv()).await.unwrap().unwrap()
}

async fn quote(client: &Client, url: &str, expected: StatusCode) -> Value {
    // A received retry already proves that the view should be withdrawn.
    // Never poll through an unexpected success while checking suspension.
    if expected == StatusCode::OK {
        loop {
            let ready = client
                .get(format!("{url}/health/ready"))
                .send()
                .await
                .unwrap();
            if ready.status() == expected {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }
    let response = client
        .post(format!("{url}/v1/quote"))
        .bearer_auth(TOKEN)
        .json(&json!({
            "chainKey":"evm:31337","kind":"EXACT_IN","sellToken":"A","buyToken":"C",
            "sellAmount":"10003","slippageBps":50,"verification":"FAST"
        }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, expected, "{body}");
    if status == StatusCode::OK {
        assert_eq!(body["estimateOnly"], true);
    } else {
        assert_eq!(body["error"], "CHAIN_NOT_READY");
        assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
    }
    body
}

async fn exercise() {
    // Gate each real HTTP response so a successful retry cannot hide a
    // failure to withdraw the previous quote while recovery is in flight.
    let (send, mut requests) = mpsc::unbounded_channel::<Reply>();
    let owner = Router::new().route(
        "/internal/chains/evm:31337/baseline",
        get(move || {
            let (reply, receive) = oneshot::channel();
            send.send(reply).unwrap();
            async move { receive.await.unwrap() }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = TOKEN.into();
    cfg.config.chains.retain(|chain| chain.key == "evm:31337");
    cfg.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    cfg.config.journal.poll_interval_ms = POLL.as_millis() as u64;
    // The normal HTTP timeout must not rescue a stalled early retry.
    cfg.config.journal.request_timeout_ms = cfg.config.journal.poll_interval_ms * 4;
    let source_task = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    let address = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    cfg.config.api.listen = address.to_string();
    let url = format!("http://{address}");
    let router_task = tokio::spawn(xone_quote_api::run(cfg));
    let client = Client::builder().no_proxy().build().unwrap();
    let mut snapshot: Value =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let unavailable = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"CHAIN_NOT_READY"})),
        )
    };
    next_request(&mut requests)
        .await
        .send((StatusCode::OK, Json(snapshot.clone())))
        .unwrap();
    let initial = quote(&client, &url, StatusCode::OK).await;
    assert_eq!(initial["snapshotRef"], snapshot["reference"]);

    let failed = next_request(&mut requests).await;
    let start = Instant::now();
    failed.send(unavailable()).unwrap();
    let retry = next_request(&mut requests).await;
    quote(&client, &url, StatusCode::SERVICE_UNAVAILABLE).await;
    snapshot["reference"]["online_generation"] = json!(2);
    snapshot["reference"]["journal_seq"] = json!(2);
    snapshot["reference"]["block"]["number_or_slot"] = json!(101);
    snapshot["reference"]["block"]["parent_hash"] = snapshot["reference"]["block"]["hash"].clone();
    snapshot["reference"]["block"]["hash"] = json!(format!("0x{}", "cd".repeat(32)));
    snapshot["pools"][2]["reserve1"] = json!("3000000");
    retry
        .send((StatusCode::OK, Json(snapshot.clone())))
        .unwrap();
    let recovered = quote(&client, &url, StatusCode::OK).await;
    assert_eq!(recovered["snapshotRef"], snapshot["reference"]);
    assert_ne!(initial["grossBuyAmount"], recovered["grossBuyAmount"]);
    assert!(
        start.elapsed() < POLL * 3 / 4,
        "missed recovery before the next tick"
    );

    // Hold the next early retry across the scheduled poll. The normal tick
    // must proceed without waiting for the owner's response or HTTP timeout.
    let failed = next_request(&mut requests).await;
    let mut last_poll = Instant::now();
    failed.send(unavailable()).unwrap();
    let late = next_request(&mut requests).await;
    assert!(last_poll.elapsed() < POLL * 3 / 4);
    quote(&client, &url, StatusCode::SERVICE_UNAVAILABLE).await;
    let regular = next_request(&mut requests).await;
    assert!((POLL * 3 / 4..POLL * 3 / 2).contains(&last_poll.elapsed()));
    last_poll = Instant::now();
    // The connection may already have been cancelled. Even if the HTTP
    // server accepts this valid reply, it is too late to reopen the view.
    let _ = late.send((StatusCode::OK, Json(snapshot)));
    quote(&client, &url, StatusCode::SERVICE_UNAVAILABLE).await;
    regular.send(unavailable()).unwrap();

    // A timed-out retry and subsequent offline polls must not cause more
    // early attempts. Check the quote again before answering each poll.
    for _ in 0..2 {
        let regular = next_request(&mut requests).await;
        assert!(
            last_poll.elapsed() >= POLL * 3 / 4,
            "unexpected extra retry"
        );
        last_poll = Instant::now();
        quote(&client, &url, StatusCode::SERVICE_UNAVAILABLE).await;
        regular.send(unavailable()).unwrap();
    }
    router_task.abort();
    source_task.abort();
}

#[tokio::test]
async fn http_baseline_503_retires_the_view_before_bounded_background_recovery() {
    timeout(POLL * 8, exercise())
        .await
        .expect("HTTP recovery stalled");
}
