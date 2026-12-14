//! Pause an actual Bank response without relying on relative task timings.
use super::{
    call, execution_bank,
    tracked::signed_request,
    witness::{configured, count_rpc, parked_submit},
    Bank,
};
use axum::{extract::State, routing::post, Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::Notify, task::JoinHandle, time::timeout};
use xone_quote_api::Api;

#[derive(Clone)]
pub(super) struct Hold {
    method: &'static str,
    armed: Arc<AtomicBool>,
    reached: Arc<Notify>,
    release: Arc<Notify>,
}

impl Hold {
    pub(super) fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    pub(super) async fn wait(&self) {
        timeout(Duration::from_secs(30), self.reached.notified())
            .await
            .expect("submission did not reach the held RPC");
    }

    pub(super) fn release(&self) {
        self.release.notify_one();
    }
}

async fn delayed_rpc(State((bank, hold)): State<(Bank, Hold)>, q: Json<Value>) -> Json<Value> {
    let pause = q.0["method"] == hold.method && hold.armed.swap(false, Ordering::SeqCst);
    let response = execution_bank::rpc(State(bank), q).await;
    if pause {
        hold.reached.notify_one();
        hold.release.notified().await;
    }
    response
}

pub(super) async fn setup(
    method: &'static str,
) -> (tempfile::TempDir, Bank, Hold, Api, JoinHandle<()>) {
    let bank = Bank::token2022(1);
    let hold = Hold {
        method,
        armed: Arc::default(),
        reached: Arc::default(),
        release: Arc::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let service = Router::new()
        .route("/", post(delayed_rpc))
        .with_state((bank.clone(), hold.clone()));
    let task = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let (mut config, snapshot) = configured(&bank, &[url], &dir.path().join("receipts.ndjson"));
    // A duplicate must not need a second permit, even before a durable intent exists.
    config.config.api.quote_concurrency = 1;
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    (dir, bank, hold, api, task)
}

async fn reject_conflicts(api: &Api, path: &str, payload: &Value) {
    let mut evidence = payload.clone();
    evidence["evidenceHash"] = "a".repeat(64).into();
    let mut forged = payload.clone();
    let mut wire = STANDARD
        .decode(payload["signedTransaction"].as_str().unwrap())
        .unwrap();
    // Keep all signature bytes unchanged but alter the signed message.
    *wire.last_mut().unwrap() ^= 1;
    forged["signedTransaction"] = STANDARD.encode(wire).into();
    let quote = path.replace("/quotes/", "/quotes/other-");
    let prep = path.replace("/preparations/", "/preparations/other-");
    for (url, body, error) in [
        (quote.as_str(), payload, "PREPARATION_QUOTE_MISMATCH"),
        (prep.as_str(), payload, "PREPARATION_QUOTE_MISMATCH"),
        (path, &evidence, "INDEPENDENT_SIMULATION_REQUIRED"),
        (path, &forged, "SIGNED_TRANSACTION_INVALID"),
    ] {
        let (status, result) = timeout(Duration::from_secs(2), call(api, url, body.clone()))
            .await
            .expect("conflicting requests must not wait for the original");
        assert_eq!(status, 422);
        assert_eq!(result["error"], error);
        assert!(result.get("feePreflight").is_none());
    }
}

#[tokio::test]
async fn same_signature_shares_preflight_and_submission_across_concurrent_requests() {
    let (_dir, bank, hold, api, task) = setup("simulateTransaction").await;
    let (path, payload, signature) = signed_request(&api, &bank, "1000").await;
    bank.calls.lock().unwrap().clear();
    hold.arm();
    let leader = parked_submit(&api, &path, &payload, Some(&hold)).await;
    let one = parked_submit(&api, &path, &payload, None).await;
    reject_conflicts(&api, &path, &payload).await;
    let two = parked_submit(&api, &path, &payload, None).await;
    hold.release();
    let (first, second, third) = timeout(Duration::from_secs(15), async {
        tokio::join!(leader, one, two)
    })
    .await
    .expect("submission left a waiter behind");
    assert_eq!(first.0, 200, "{}", first.1["error"]);
    assert_eq!(first.1["state"], "SUBMITTED");
    assert!(first.1["signature"] == signature);
    assert!(first == second && first == third);
    let config = (*api.config).clone();
    drop(api);
    let restored = Api::new(config).unwrap();
    let replay = call(&restored, &path, payload).await;
    assert!(first == replay);
    for method in ["getFeeForMessage", "simulateTransaction", "sendTransaction"] {
        assert_eq!(count_rpc(&bank, method), 1, "{method}");
    }
    task.abort();
}
