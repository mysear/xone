//! Recover wallet submissions without a client-side signature list.
use super::{call, execution_bank, wallet_worker, Bank, AUTH};
use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::Request,
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Notify;
use tower::ServiceExt;
use xone_quote_api::Api;

const CHAIN: &str = "solana:mainnet-beta";
const TENANT: &str = "transaction-lifecycle-tenant-fixture";

async fn request(api: &Api, token: &str, raw: String, expected: u16) -> Value {
    let response = api
        .handler()
        .oneshot(
            Request::post("/v1/transactions/solana/tracked")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(raw))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), expected);
    let bytes = to_bytes(response.into_body(), 4 << 20).await.unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    for field in [
        "signedTransaction",
        "unsignedTransaction",
        "preparation",
        "context",
    ] {
        assert!(!text.contains(&format!("\"{field}\"")));
    }
    serde_json::from_slice(&bytes).unwrap()
}

pub(super) async fn page(api: &Api, mut options: Value) -> Value {
    options["chainKey"] = CHAIN.into();
    let result = request(api, AUTH, options.to_string(), 200).await;
    assert_eq!(result["chainKey"], CHAIN);
    assert_eq!(result["productionReady"], false);
    assert!(result["items"].is_array());
    assert!(result.get("nextAfter").is_some());
    result
}

async fn invalid_requests(api: &Api) {
    let valid = json!({"chainKey":CHAIN}).to_string();
    request(api, "invalid", valid.clone(), 401).await;
    request(api, TENANT, valid, 403).await;
    request(
        api,
        AUTH,
        r#"{"chainKey":"solana:mainnet-beta","limit":1,"limit":2}"#.into(),
        400,
    )
    .await;
    for body in [
        json!({}),
        json!({"chainKey":"evm:8453"}),
        json!({"chainKey":CHAIN,"limit":0}),
        json!({"chainKey":CHAIN,"limit":51}),
        json!({"chainKey":CHAIN,"limit":11,"refresh":true}),
        json!({"chainKey":CHAIN,"activeOnly":"true"}),
        json!({"chainKey":CHAIN,"after":null}),
        json!({"chainKey":CHAIN,"after":"0".repeat(88)}),
        json!({"chainKey":CHAIN,"after":bs58::encode([1;63]).into_string()}),
        json!({"chainKey":CHAIN,"signedTransaction":"forbidden"}),
    ] {
        let error = request(api, AUTH, body.to_string(), 400).await;
        assert_eq!(error["error"], "INVALID_RECEIPT_REQUEST");
    }
    request(
        api,
        AUTH,
        json!({"chainKey":"solana:other"}).to_string(),
        404,
    )
    .await;
}

pub(super) async fn signed_request(api: &Api, bank: &Bank, buy: &str) -> (String, Value, Value) {
    let mut quote = bank.request();
    quote["buyAmount"] = buy.into();
    let (s, q) = call(api, "/v1/quote-exact-out", quote).await;
    assert_eq!(s, 200, "{}", q["error"]);
    let prefix = format!("/v1/quotes/{}", q["quoteId"].as_str().unwrap());
    let (s, p) = call(
        api,
        &format!("{prefix}/prepare"),
        json!({"sourceTokenAccount":bank.data["sourceTokenAccount"],"createDestinationAta":true}),
    )
    .await;
    assert_eq!(s, 200, "{}", p["error"]);
    let prefix = format!(
        "{prefix}/preparations/{}",
        p["preparationHash"].as_str().unwrap()
    );
    let (s, e) = call(api, &format!("{prefix}/simulate-independent"), Value::Null).await;
    assert_eq!(s, 200, "{}", e["error"]);
    let signed = wallet_worker(
        bank,
        "sign",
        p["unsignedTransaction"].as_str().unwrap(),
        "ready",
    )
    .await;
    let payload = json!({"signedTransaction":signed["signedTransaction"],"confirm":true,"evidenceHash":e["evidenceHash"]});
    (
        format!("{prefix}/submit"),
        payload,
        signed["signature"].clone(),
    )
}

pub(super) async fn submit(api: &Api, bank: &Bank, buy: &str) -> Value {
    let (path, payload, signature) = signed_request(api, bank, buy).await;
    let (s, r) = call(api, &path, payload).await;
    assert_eq!(s, 200, "{}", r["error"]);
    assert!(r["signature"] == signature);
    r
}

#[derive(Clone, Default)]
struct Pause {
    observed: Arc<Notify>,
    release: Arc<Notify>,
    stall_next_status: Arc<AtomicBool>,
    finish_stall: Arc<Notify>,
}

// Hold an already computed processed response while a newer lookup finalizes.
async fn delayed_rpc(State((bank, pause)): State<(Bank, Pause)>, q: Json<Value>) -> Json<Value> {
    let is_status = q.0["method"] == "getSignatureStatuses";
    let result = execution_bank::rpc(State(bank), q).await;
    if is_status && pause.stall_next_status.swap(false, Ordering::SeqCst) {
        pause.finish_stall.notified().await;
    }
    if result.0["result"]["value"][0]["confirmationStatus"] == "processed" {
        pause.observed.notify_one();
        pause.release.notified().await;
    }
    result
}

async fn check_refresh_budgets(
    config: &xone_config::ConfigSnapshot,
    bank: &Bank,
    pause: &Pause,
    saved: &[Value; 2],
) {
    // Separate journal copies keep the initial pair refreshable for each run.
    let directory = tempfile::tempdir().unwrap();
    for quota in [true, false] {
        let mut copy = config.clone();
        let path = directory.path().join(if quota {
            "quota.ndjson"
        } else {
            "deadline.ndjson"
        });
        std::fs::copy(&copy.config.api.transaction_receipt_journal, &path).unwrap();
        copy.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
        if quota {
            copy.config.api.requests_per_minute = 1;
        } else {
            copy.config.simulation.timeout_ms = 4000;
            pause.stall_next_status.store(true, Ordering::SeqCst);
        }
        let api = Api::new(copy).unwrap();
        if quota {
            // Both admissions must fall in the same fixed one-minute window.
            let elapsed = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis();
            let left = 60_000 - (elapsed % 60_000) as u64;
            if left < 5000 {
                tokio::time::sleep(Duration::from_millis(left + 1)).await;
            }
        }
        let start = bank.calls.lock().unwrap().len();
        let result = page(&api, json!({"refresh":true})).await;
        if !quota {
            pause.finish_stall.notify_one();
            assert!(!pause.stall_next_status.load(Ordering::SeqCst));
        }
        let (ok, failed, error, reads) = if quota {
            (0usize, 1usize, "RATE_LIMITED", 1)
        } else {
            (1, 0, "SIMULATION_TIMEOUT", 2)
        };
        assert_eq!(
            result["items"][failed],
            json!({"receipt":saved[failed],"error":error})
        );
        let success = &result["items"][ok];
        assert!(success.get("error").is_none());
        assert_eq!(success["receipt"]["signature"], saved[ok]["signature"]);
        assert_eq!(success["receipt"]["state"], "FINALIZED");
        let calls = bank.calls.lock().unwrap();
        assert_eq!(
            calls[start..]
                .iter()
                .filter(|m| *m == "getSignatureStatuses")
                .count(),
            reads
        );
        assert_eq!(
            calls[start..]
                .iter()
                .filter(|m| *m == "getTransaction")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn restart_pages_isolate_failed_reads_and_ignore_late_refreshes() {
    let bank = Bank::token2022(1);
    let pause = Pause::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let service = Router::new()
        .route("/", post(delayed_rpc))
        .with_state((bank.clone(), pause.clone()));
    let task = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    let (base, snapshot) = bank.api_with_manifest(
        &url,
        Some(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/sbf-runtime/token2022.json"
        )),
    );
    let mut config = (*base.config).clone();
    drop(base);
    config.config.simulation.timeout_ms = 10_000;
    let directory = tempfile::tempdir().unwrap();
    let c = &mut config.config.api;
    c.auth_token = config.token.clone();
    c.transaction_submission_enabled = true;
    c.transaction_submission_chains = vec![CHAIN.into()];
    c.transaction_max_pending = 2;
    c.transaction_receipt_journal = directory
        .path()
        .join("receipts.ndjson")
        .to_str()
        .unwrap()
        .into();
    c.tenants.insert(
        "reader".into(),
        xone_config::TenantPolicy {
            auth_token: TENANT.into(),
            allowed_chains: vec![CHAIN.into()],
            allowed_sources: vec![snapshot.source.clone()],
            allowed_liquidity_sources: vec!["local-amm".into()],
            allowed_modes: vec!["EXACT_OUT".into()],
            allowed_verifications: vec!["FAST".into()],
            quote_requests_per_minute: 60,
            quote_mode_requests_per_minute: None,
            simulation_requests_per_minute: 30,
        },
    );
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let sent = submit(&api, &bank, "1000").await;
    *bank.mode.lock().unwrap() = "send_uncertain".into();
    let uncertain = submit(&api, &bank, "999").await;
    assert_eq!(sent["state"], "SUBMITTED");
    assert_eq!(uncertain["state"], "UNKNOWN");
    let mut saved = [sent, uncertain];
    saved.sort_by_key(|r| r["signature"].as_str().unwrap().to_owned());
    let first = saved[0]["signature"].as_str().unwrap();
    drop(api);
    *bank.mode.lock().unwrap() = "ready".into();
    check_refresh_budgets(&config, &bank, &pause, &saved).await;

    // No replica, quotes or wallet state in this process.
    let api = Api::new(config.clone()).unwrap();
    let calls = bank.calls.lock().unwrap().len();
    invalid_requests(&api).await;
    let a = page(&api, json!({"limit":1})).await;
    assert_eq!(a["items"], json!([{"receipt":saved[0]}]));
    assert_eq!(a["nextAfter"], first);
    let b = page(&api, json!({"after":a["nextAfter"],"limit":1})).await;
    assert_eq!(b["items"], json!([{"receipt":saved[1]}]));
    assert!(b["nextAfter"].is_null());
    assert_eq!(bank.calls.lock().unwrap().len(), calls);

    let slot = bank.transactions.lock().unwrap().get_mut(first).unwrap()["slot"].take();
    let mixed = page(&api, json!({"refresh":true})).await;
    assert_eq!(mixed["items"][0]["error"], "RECEIPT_STALE_RPC");
    assert_eq!(mixed["items"][0]["receipt"], saved[0]);
    let second = &mixed["items"][1];
    assert!(second.get("error").is_none());
    assert_eq!(second["receipt"]["signature"], saved[1]["signature"]);
    assert_eq!(second["receipt"]["state"], "FINALIZED");
    assert_eq!(second["receipt"]["settlement"]["verified"], true);
    bank.transactions.lock().unwrap().get_mut(first).unwrap()["slot"] = slot;
    drop(api);

    let api = Api::new(config.clone()).unwrap();
    assert_eq!(
        page(&api, json!({})).await["items"],
        json!([{"receipt":saved[0]}])
    );
    *bank.mode.lock().unwrap() = "submit_pending".into();
    let finalize = async {
        pause.observed.notified().await;
        *bank.mode.lock().unwrap() = "ready".into();
        let (s, r) = call(&api, &format!("/v1/transactions/{first}"), Value::Null).await;
        assert_eq!(s, 200);
        assert_eq!(r["state"], "FINALIZED");
        pause.release.notify_one();
        r
    };
    let (late, finalized) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(page(&api, json!({"refresh":true})), finalize)
    })
    .await
    .unwrap();
    assert_eq!(late["items"], json!([{"receipt":finalized}]));
    drop(api);
    let api = Api::new(config).unwrap();
    let calls = bank.calls.lock().unwrap().len();
    assert_eq!(page(&api, json!({})).await["items"], json!([]));
    let all = page(&api, json!({"activeOnly":false,"refresh":true})).await;
    assert_eq!(all["items"], json!([{"receipt":finalized},second]));
    let trace = bank.calls.lock().unwrap();
    assert_eq!(trace.len(), calls);
    assert_eq!(trace.iter().filter(|m| *m == "sendTransaction").count(), 2);
    task.abort();
}
