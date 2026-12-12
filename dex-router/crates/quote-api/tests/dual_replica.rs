//! Two independent consumers of one HTTP journal. Only the owner is simulated.
#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

use axum::{
    body::{to_bytes, Body},
    extract::{Query, State},
    http::{Request, StatusCode},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    Arc, Mutex,
};
use tokio::{
    sync::Notify,
    time::{timeout, Duration},
};
use tower::ServiceExt;
use xone_domain::{hash, Record, Snapshot};
use xone_quote_api::Api;

const CHAIN: &str = "evm:31337";
const RESERVE_IN: u64 = 1_000_000;
const AMOUNT: u64 = 10_003;

fn reserve_out(seq: u64) -> u64 {
    1_000_000 + 100_000 * seq
}

fn bank(seq: u64) -> Snapshot {
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    s.reference.journal_seq = seq;
    let block = &mut s.reference.block;
    block.number_or_slot += seq - 1;
    block.timestamp_ms += (seq - 1) * 1000;
    block.hash = format!("0x{seq:064x}");
    block.parent_hash = format!("0x{:064x}", seq - 1);
    s.pools.truncate(1);
    let pool = &mut s.pools[0];
    pool.token0 = format!("0x{:040x}", 31);
    pool.token1 = format!("0x{:040x}", 32);
    pool.reserve0 = RESERVE_IN.to_string().parse().unwrap();
    pool.reserve1 = reserve_out(seq).to_string().parse().unwrap();
    bound_v2_snapshot::bind(&mut s);
    s
}

#[derive(Default)]
struct Link {
    head: Arc<AtomicU64>,
    checkpoint: Mutex<Option<Snapshot>>,
    reads: AtomicU64,
    offline: AtomicBool,
    pause: AtomicBool,
    started: Notify,
    resume: Notify,
    cursors: Mutex<Vec<u64>>,
}

async fn baseline(State(link): State<Arc<Link>>) -> Result<Json<Snapshot>, StatusCode> {
    if link.offline.load(SeqCst) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    if link.pause.swap(false, SeqCst) {
        link.started.notify_one();
        link.resume.notified().await;
    }
    link.reads.fetch_add(1, SeqCst);
    let checkpoint = link.checkpoint.lock().unwrap().clone();
    Ok(Json(
        checkpoint.unwrap_or_else(|| bank(link.head.load(SeqCst))),
    ))
}

#[derive(Deserialize)]
struct Cursor {
    after: u64,
}

async fn journal(State(link): State<Arc<Link>>, Query(cursor): Query<Cursor>) -> Json<Vec<Record>> {
    link.cursors.lock().unwrap().push(cursor.after);
    Json(
        (cursor.after + 1..=link.head.load(SeqCst))
            .map(|seq| {
                let s = bank(seq);
                Record {
                    kind: "BLOCK_COMMIT".into(),
                    record_id: hash(&s.reference).unwrap(),
                    payload_hash: hash(&s.pools).unwrap(),
                    reference: s.reference,
                    pools: s.pools,
                    normalized_facts: None,
                }
            })
            .collect(),
    )
}

async fn serve(head: &Arc<AtomicU64>) -> (Arc<Link>, String, tokio::task::JoinHandle<()>) {
    let link = Arc::new(Link {
        head: head.clone(),
        ..Default::default()
    });
    let app = Router::new()
        .route("/internal/chains/evm:31337/baseline", get(baseline))
        .route("/internal/chains/evm:31337/journal", get(journal))
        .with_state(link.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (link, url, server)
}

fn router(urls: &[&str], versions: usize) -> Api {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.chains.retain(|c| c.key == CHAIN);
    config.config.journal.source_urls = urls.iter().map(|s| s.to_string()).collect();
    config.config.journal.request_timeout_ms = 30_000;
    config
        .config
        .api
        .quote_view_budget
        .as_mut()
        .unwrap()
        .per_chain_views = versions;
    Api::new(config).unwrap()
}

async fn call(api: &Api, path: &str, body: Option<Value>, status: StatusCode) -> Value {
    let request = Request::builder().uri(path);
    let request = match body {
        Some(v) => request
            .method("POST")
            .header("content-type", "application/json")
            .body(Body::from(v.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = api.handler().oneshot(request).await.unwrap();
    let actual = response.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(actual, status, "{path} {value}");
    value
}

async fn quote(api: &Api, exact_out: bool, status: StatusCode) -> Value {
    let mut body = json!({
        "chainKey":CHAIN, "sellToken":format!("0x{:040x}",31), "buyToken":format!("0x{:040x}",32),
        "caller":format!("0x{:040x}",51), "recipient":format!("0x{:040x}",52),
        "slippageBps":0, "verification":"FAST"
    });
    let path = if exact_out {
        body["kind"] = json!("EXACT_OUT");
        body["buyAmount"] = json!(AMOUNT.to_string());
        body["maxSellAmount"] = json!("20000");
        "/v1/quote-exact-out"
    } else {
        body["kind"] = json!("EXACT_IN");
        body["sellAmount"] = json!(AMOUNT.to_string());
        "/v1/quote"
    };
    call(api, path, Some(body), status).await
}

async fn unavailable(api: &Api) {
    let status = StatusCode::SERVICE_UNAVAILABLE;
    assert_eq!(
        call(api, "/health/ready", None, status).await["ready"],
        false
    );
    for exact_out in [false, true] {
        assert_eq!(
            quote(api, exact_out, status).await["error"],
            "CHAIN_NOT_READY"
        );
    }
}

async fn verify(api: &Api, expected: Snapshot) {
    assert_eq!(
        call(api, "/health/ready", None, StatusCode::OK).await["ready"],
        true
    );
    let view = api.replica.view(CHAIN).unwrap();
    assert_eq!(view.reference, expected.reference);
    assert_eq!(*view.pools, expected.pools);
    let reserve = reserve_out(expected.reference.journal_seq);
    let output = AMOUNT * 997 * reserve / (RESERVE_IN * 1000 + AMOUNT * 997);
    let input = 1 + RESERVE_IN * AMOUNT * 1000 / ((reserve - AMOUNT) * 997);
    for (exact_out, sold, bought) in [(false, AMOUNT, output), (true, input, AMOUNT)] {
        let q = quote(api, exact_out, StatusCode::OK).await;
        assert_eq!(q["snapshotRef"], json!(expected.reference));
        assert_eq!(q["quoteViewId"], hash(&expected.reference).unwrap());
        assert_eq!(q["graphVersion"], view.graph_version);
        assert_eq!(q["consumedIn"], sold.to_string());
        assert_eq!(q["grossBuyAmount"], bought.to_string());
    }
}

#[tokio::test]
async fn independent_consumers_keep_quoting_during_cold_recovery_and_reader_pressure() {
    let head = Arc::new(AtomicU64::new(1));
    let (a, url_a, server_a) = serve(&head).await;
    let (b, url_b, server_b) = serve(&head).await;
    let healthy = router(&[&url_a], 8);
    let peer = router(&[&url_b], 8);
    for seq in 1..=2 {
        head.store(seq, SeqCst);
        tokio::join!(healthy.sync_sources(), peer.sync_sources());
        verify(&healthy, bank(seq)).await;
        verify(&peer, bank(seq)).await;
    }

    let retired = peer.replica.view(CHAIN).unwrap();
    b.offline.store(true, SeqCst);
    peer.sync_sources().await;
    assert!(!retired.is_valid());
    unavailable(&peer).await;
    verify(&healthy, bank(2)).await;
    drop(peer);

    b.offline.store(false, SeqCst);
    b.pause.store(true, SeqCst);
    let cold = router(&[&url_b], 1);
    let drive = async {
        timeout(Duration::from_secs(10), b.started.notified())
            .await
            .unwrap();
        unavailable(&cold).await;
        for seq in 3..=4 {
            head.store(seq, SeqCst);
            healthy.sync_sources().await;
            verify(&healthy, bank(seq)).await;
        }
        assert!(cold.replica.last_reference(CHAIN).unwrap().is_none());
        b.resume.notify_one();
    };
    tokio::join!(cold.sync_sources(), drive);

    // Pin only a reader on the rebuilt bank, without any quote cache entry.
    let slow = cold.replica.quote_view(CHAIN).unwrap();
    assert_eq!(slow.reference, bank(4).reference);
    assert_eq!(*slow.pools, bank(4).pools);
    head.store(5, SeqCst);
    tokio::join!(healthy.sync_sources(), cold.sync_sources());
    assert_eq!(
        cold.replica.last_reference(CHAIN).unwrap(),
        Some(bank(5).reference)
    );
    verify(&healthy, bank(5)).await;
    for exact_out in [false, true] {
        assert_eq!(
            quote(&cold, exact_out, StatusCode::SERVICE_UNAVAILABLE).await["error"],
            "QUOTE_VIEW_BUDGET_EXHAUSTED"
        );
    }
    assert_eq!(
        healthy
            .replica
            .quote_view_stats(CHAIN)
            .unwrap()
            .total_rejected,
        0
    );
    assert_eq!(
        cold.replica.quote_view_stats(CHAIN).unwrap().chain_rejected,
        2
    );
    drop(slow);
    assert_eq!(cold.replica.quote_view_stats(CHAIN).unwrap().chain_views, 0);
    verify(&cold, bank(5)).await;
    assert_eq!(*a.cursors.lock().unwrap(), [1, 2, 3, 4]);
    assert_eq!(*b.cursors.lock().unwrap(), [1, 4]);
    server_a.abort();
    server_b.abort();
}

#[tokio::test]
async fn fallback_cannot_restore_an_old_branch_after_a_nonquotable_generation() {
    let head = Arc::new(AtomicU64::new(1));
    let (primary, url_a, server_a) = serve(&head).await;
    let (stale, url_b, server_b) = serve(&head).await;
    let api = router(&[&url_a, &url_b], 8);
    api.sync_sources().await;
    verify(&api, bank(1)).await;
    let old = api.replica.quote_view(CHAIN).unwrap();
    assert_eq!(stale.reads.load(SeqCst), 0);

    // A valid new authority checkpoint whose entire scope is simulation-only.
    // Reserve-only V2 admits this token behavior, unlike bound V2 swap state.
    let mut revoked = bank(2);
    revoked.reference.online_generation = 2;
    revoked.reference.canonical_epoch = 2;
    let pool = &mut revoked.pools[0];
    pool.v2 = None;
    pool.protocol = "uniswap-v2".into();
    pool.adapter_version = "uniswap-v2/1".into();
    pool.token_behavior = "simulation-only".into();
    revoked.reference.adapter_set_hash = hash(&["uniswap-v2/1"]).unwrap();
    revoked.reference.scope_hash = xone_domain::scope_hash(&revoked.pools).unwrap();
    revoked.validate("chain-parser-go", 1).unwrap();
    assert!(xone_routing::Graph::build(&revoked.pools)
        .unwrap()
        .adjacency
        .is_empty());
    *primary.checkpoint.lock().unwrap() = Some(revoked);
    api.sync_sources().await;
    assert_eq!(primary.reads.load(SeqCst), 2);
    assert_eq!(stale.reads.load(SeqCst), 1);
    assert!(!old.is_valid());
    unavailable(&api).await;

    // The floor must survive subsequent polls with only the stale source.
    primary.offline.store(true, SeqCst);
    api.sync_sources().await;
    assert_eq!(stale.reads.load(SeqCst), 2);
    unavailable(&api).await;
    let mut recovered = bank(3);
    recovered.reference.online_generation = 3;
    recovered.reference.canonical_epoch = 3;
    *primary.checkpoint.lock().unwrap() = Some(recovered.clone());
    primary.offline.store(false, SeqCst);
    api.sync_sources().await;
    verify(&api, recovered).await;
    assert!(!old.is_valid());
    assert_eq!(stale.reads.load(SeqCst), 2);
    server_a.abort();
    server_b.abort();
}
