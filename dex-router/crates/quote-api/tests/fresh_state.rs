use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use xone_domain::{Record, Snapshot};
#[path = "support/address_baseline.rs"]
mod address_baseline;
use address_baseline::{A, C};
use xone_observability::now_ms;
use xone_quote_api::{Api, QuoteRequest};

fn baseline() -> Snapshot {
    let mut bank = address_baseline::baseline();
    bank.reference.block.timestamp_ms = now_ms();
    bank
}

fn advance(bank: &Snapshot) -> Snapshot {
    let mut next = bank.clone();
    next.reference.journal_seq += 1;
    let block = &mut next.reference.block;
    block.number_or_slot += 1;
    block.parent_hash = bank.reference.block.hash.clone();
    block.hash = format!("0x{:064x}", block.number_or_slot);
    block.timestamp_ms = now_ms();
    next
}

fn commit(bank: &Snapshot) -> Record {
    Record {
        reference: bank.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        record_id: xone_domain::hash(&bank.reference).unwrap(),
        payload_hash: xone_domain::hash(&bank.pools).unwrap(),
        pools: bank.pools.clone(),
        normalized_facts: None,
    }
}

fn request() -> QuoteRequest {
    serde_json::from_value(json!({
        "chainKey":"evm:31337","kind":"EXACT_IN","sellToken":A,"buyToken":C,
        "sellAmount":"10003","slippageBps":50,"verification":"FAST",
        "caller":"0x0000000000000000000000000000000000000001",
        "recipient":"0x0000000000000000000000000000000000000002"
    }))
    .unwrap()
}

#[tokio::test]
async fn lagging_head_cannot_undo_a_committed_advance_or_another_owner_child() {
    for (child_first, observed_child) in [
        (None, false), (Some(true), false), (Some(false), false),
        (Some(true), true), (Some(false), true),
    ] {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let initial = baseline();
        let next = advance(&initial);
        let mut servers = Vec::new();
        config.config.journal.source_urls.clear();
        let calls = Arc::new(AtomicUsize::new(0));
        let advance_local = Arc::new(tokio::sync::Notify::new());
        for child in [false, true] {
            if child && child_first.is_none() {
                continue;
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            config.config.journal.source_urls.push(format!("http://{}", listener.local_addr().unwrap()));
            let old = initial.reference.clone();
            let new = next.reference.clone();
            let reads = calls.clone();
            let signal = advance_local.clone();
            let owner = axum::Router::new().route(
                "/internal/chains/evm:31337/quote-head",
                axum::routing::get(move || {
                    let retry = reads.fetch_add(1, Ordering::SeqCst) >= if child_first.is_some() { 2 } else { 1 };
                    let snapshot = if child || retry { new.clone() } else { old.clone() };
                    let head = if observed_child { new.block.clone() } else { snapshot.block.clone() };
                    let signal = signal.clone();
                    async move {
                        if !retry && child_first.is_none_or(|first| first != child) {
                            signal.notify_one();
                            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        }
                        axum::Json(json!({"snapshotRef":snapshot,"observedHead":head,
                                          "observedAtMs":now_ms()}))
                    }
                }),
            );
            servers.push(tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() }));
        }
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(initial).unwrap();
        let mut req = request();
        // In the two-source case local progress alone would still allow H.
        // Only the child's independent observation should trigger a retry.
        req.state_policy = Some(serde_json::from_value(json!({
            "consistency":"HEAD","maxAgeBlocks":u64::from(child_first.is_some())
        })).unwrap());
        let quote = api.quote(req);
        tokio::pin!(quote);
        tokio::select! {
            result = &mut quote => panic!("premature quote {result:?}"),
            _ = advance_local.notified() => api.replica.apply(commit(&next)).unwrap(),
        }
        let result = quote.await.unwrap();
        for server in servers {
            server.abort();
        }
        assert_eq!(result["snapshotRef"], json!(next.reference));
        assert_eq!(calls.load(Ordering::SeqCst), if child_first.is_some() { 4 } else { 2 });
    }
}

#[tokio::test]
async fn stalled_secondary_does_not_consume_the_entire_quote_budget() {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.journal.source_urls.clear();
    config.config.api.quote_timeout_ms = 800;
    let bank = baseline();
    let mut servers = Vec::new();
    let calls = Arc::new(AtomicUsize::new(0));
    for stall in [true, false] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.config.journal.source_urls.push(format!("http://{}", listener.local_addr().unwrap()));
        let reference = bank.reference.clone();
        let reads = calls.clone();
        let owner = axum::Router::new().route(
            "/internal/chains/evm:31337/quote-head",
            axum::routing::get(move || {
                reads.fetch_add(1, Ordering::SeqCst);
                let snapshot = reference.clone();
                async move {
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    axum::Json(json!({"snapshotRef":snapshot,"observedHead":snapshot.block,
                                      "observedAtMs":now_ms()}))
                }
            }),
        );
        servers.push(tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() }));
    }
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(bank.clone()).unwrap();
    let mut req = request();
    req.state_policy =
        Some(serde_json::from_value(json!({"consistency":"HEAD","maxAgeBlocks":0})).unwrap());
    let result = api.quote(req).await;
    for server in servers {
        server.abort();
    }
    assert_eq!(result.unwrap()["snapshotRef"], json!(bank.reference));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn default_freshness_wait_recovers_across_continuous_writer_handoff() {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.routing.max_state_age_ms = 60_000;
    let api = Api::new(config).unwrap();
    let mut old = baseline();
    old.reference.block.timestamp_ms -= 120_000;
    api.replica.install_baseline(old.clone()).unwrap();
    let mut next = advance(&old);
    next.reference.writer_epoch += 1;
    let quote = api.quote(request());
    tokio::pin!(quote);
    tokio::select! {
        biased;
        result = &mut quote => panic!("stale view must wait: {result:?}"),
        _ = std::future::ready(()) => api.replica.apply(commit(&next)).unwrap(),
    };
    let result = quote.await.unwrap();
    assert_eq!(result["snapshotRef"], json!(next.reference));
    assert!(result.get("statePolicy").is_none());
}

#[tokio::test]
async fn intermediate_commit_below_observed_head_does_not_spend_the_retry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    let api = Api::new(config).unwrap();
    let initial = baseline();
    api.replica.install_baseline(initial.clone()).unwrap();
    let middle = advance(&initial);
    let latest = advance(&middle);
    let reads = Arc::new(AtomicUsize::new(0));
    let owner = axum::Router::new().route(
        "/internal/chains/evm:31337/quote-head",
        axum::routing::get({
            let reads = reads.clone();
            let replica = api.replica.clone();
            let head = latest.reference.block.clone();
            let final_commit = commit(&latest);
            move || {
                let snapshot = replica.view("evm:31337").unwrap().reference.clone();
                if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                    replica.apply(commit(&middle)).unwrap();
                    let replica = replica.clone();
                    let final_commit = final_commit.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                        replica.apply(final_commit).unwrap();
                    });
                }
                let response = json!({
                    "snapshotRef":snapshot,"observedHead":head,"observedAtMs":now_ms()
                });
                async move { axum::Json(response) }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    let mut req = request();
    req.state_policy =
        Some(serde_json::from_value(json!({"consistency":"HEAD","maxAgeBlocks":0})).unwrap());
    let quote = api.quote(req).await.unwrap();
    server.abort();
    assert_eq!(quote["snapshotRef"], json!(latest.reference));
    assert_eq!(quote["stateAgeBlocks"], 0);
    assert_eq!(reads.load(Ordering::SeqCst), 2);
}
