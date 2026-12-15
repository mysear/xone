use axum::{routing::get, Json, Router};
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
    time::{sleep, timeout, Instant},
};
use xone_domain::Snapshot;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

const POLL: Duration = Duration::from_millis(1600);
const TOKEN: &str = "http-baseline-recovery-local-test";
type Reply = oneshot::Sender<(StatusCode, Json<Value>)>;

async fn next_request(requests: &mut mpsc::UnboundedReceiver<Reply>) -> Reply {
    timeout(POLL * 2, requests.recv()).await.unwrap().unwrap()
}

async fn ready(client: &Client, url: &str) -> StatusCode {
    client
        .get(format!("{url}/health/ready"))
        .send()
        .await
        .unwrap()
        .status()
}

async fn quote(client: &Client, url: &str, expected: StatusCode, kind: &str) -> Value {
    let mut request = json!({
        "chainKey":"evm:31337","kind":kind,
        "sellToken": format!("0x{:040x}", 31), "buyToken": format!("0x{:040x}", 33),
        "slippageBps":50,"verification":"FAST"
    });
    let path = match kind {
        "EXACT_IN" => {
            request["sellAmount"] = json!("10003");
            "quote"
        }
        "EXACT_OUT" => {
            request["buyAmount"] = json!("10003");
            request["maxSellAmount"] = json!("20000");
            "quote-exact-out"
        }
        _ => unreachable!(),
    };
    let response = client
        .post(format!("{url}/v1/{path}"))
        .bearer_auth(TOKEN)
        .json(&request)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, expected, "{body}");
    if status == StatusCode::OK {
        assert_eq!(body["estimateOnly"], true);
        assert_eq!(body["kind"], kind);
    } else {
        assert_eq!(body["error"], "CHAIN_NOT_READY");
        assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
    }
    body
}

async fn estimates(client: &Client, url: &str, expected: StatusCode) -> (Value, Value) {
    tokio::join!(
        quote(client, url, expected, "EXACT_IN"),
        quote(client, url, expected, "EXACT_OUT")
    )
}

// Release the owner only after both new requests have reached the Router.
// Merely spawning two client futures would race the recovery publication.
async fn wait_for_admission(client: &Client, url: &str) {
    loop {
        let metrics = client
            .get(format!("{url}/metrics"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .text()
            .await
            .unwrap();
        if metrics
            .lines()
            .any(|line| line == "xone_quote_requests_total 4")
        {
            assert!(metrics
                .lines()
                .any(|line| line == "xone_quote_success_total 2"));
            assert!(metrics
                .lines()
                .any(|line| line == "xone_quote_failed_total 0"));
            return;
        }
        tokio::task::yield_now().await;
    }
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
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    for (pool, (left, right)) in bank
        .pools
        .iter_mut()
        .zip([(31, 32), (32, 33), (31, 33), (31, 33)])
    {
        pool.token0 = format!("0x{left:040x}");
        pool.token1 = format!("0x{right:040x}");
    }
    bound_v2_snapshot::bind(&mut bank);
    let initial = json!(bank);
    let unavailable = || {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"CHAIN_NOT_READY"})),
        )
    };
    next_request(&mut requests)
        .await
        .send((StatusCode::OK, Json(initial.clone())))
        .unwrap();
    while ready(&client, &url).await != StatusCode::OK {
        sleep(Duration::from_millis(10)).await;
    }
    let (initial_in, initial_out) = estimates(&client, &url, StatusCode::OK).await;
    assert_eq!(initial_in["snapshotRef"], initial["reference"]);
    assert_eq!(initial_out["snapshotRef"], initial["reference"]);

    let failed = next_request(&mut requests).await;
    let start = Instant::now();
    failed.send(unavailable()).unwrap();
    let retry = next_request(&mut requests).await;
    assert_eq!(ready(&client, &url).await, StatusCode::SERVICE_UNAVAILABLE);
    let waiting = estimates(&client, &url, StatusCode::OK);
    tokio::pin!(waiting);
    tokio::select! {
        _ = &mut waiting => panic!("quotes returned before recovery"),
        _ = wait_for_admission(&client, &url) => {}
    }
    bank.reference.online_generation = 2;
    bank.reference.journal_seq = 2;
    bank.reference.block.number_or_slot = 101;
    bank.reference.block.parent_hash = bank.reference.block.hash.clone();
    bank.reference.block.hash = format!("0x{}", "cd".repeat(32));
    bank.pools[2].reserve1 = xone_domain::Amount(3_000_000u64.into());
    bound_v2_snapshot::bind(&mut bank);
    let snapshot = json!(bank);
    retry
        .send((StatusCode::OK, Json(snapshot.clone())))
        .unwrap();
    let (recovered_in, recovered_out) = waiting.await;
    assert_eq!(recovered_in["snapshotRef"], snapshot["reference"]);
    assert_eq!(recovered_out["snapshotRef"], snapshot["reference"]);
    assert_ne!(initial_in["grossBuyAmount"], recovered_in["grossBuyAmount"]);
    assert_ne!(
        initial_out["requiredSellAmount"],
        recovered_out["requiredSellAmount"]
    );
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
    timeout(
        POLL / 2,
        estimates(&client, &url, StatusCode::SERVICE_UNAVAILABLE),
    )
    .await
    .expect("quotes waited for the next normal poll");
    let regular = next_request(&mut requests).await;
    assert!((POLL * 3 / 4..POLL * 3 / 2).contains(&last_poll.elapsed()));
    last_poll = Instant::now();
    // The connection may already have been cancelled. Even if the HTTP
    // server accepts this valid reply, it is too late to reopen the view.
    let _ = late.send((StatusCode::OK, Json(snapshot)));
    estimates(&client, &url, StatusCode::SERVICE_UNAVAILABLE).await;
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
        estimates(&client, &url, StatusCode::SERVICE_UNAVAILABLE).await;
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
