use super::*;
pub(super) async fn fixture(label: &str) -> Parser {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    cfg.config.state.path = std::env::temp_dir()
        .join(format!(
            "xone-scope-{label}-{}-{}",
            std::process::id(),
            now_ms()
        ))
        .to_string_lossy()
        .into();
    cfg.token = "unit-test-explicit-api-token-12345".into();
    let snapshot = crate::owner_baseline::snapshot(now_ms());
    let source = Arc::new(move |_: &Chain| Ok(snapshot.clone()));
    let mut parser = Parser::with_source(cfg, Some(source)).unwrap();
    parser.start().await.unwrap();
    let (catalog, _) = crate::owner_baseline::normal_bank::archive();
    Arc::make_mut(&mut parser.config).config.chains[0].pools = catalog.pools;
    parser
}
#[tokio::test]
async fn authenticated_scope_control_uses_current_complete_generation() {
    let parser = fixture("http").await;
    let chain = parser.config.config.chains[0].key.clone();
    let snapshot = parser.current(&chain).unwrap();
    let id = snapshot.pools[0].pool_id.clone();
    let request = |body: String| {
        axum::http::Request::builder()
            .method("POST")
            .uri("/")
            .body(axum::body::Body::from(body))
            .unwrap()
    };
    let good =
        json!({"pool_ids":[id],"expected_online_generation":snapshot.reference.online_generation})
            .to_string();
    let response = ensure_pool_scope(
        State(parser.clone()),
        Path(chain.clone()),
        HeaderMap::new(),
        request(good.clone()),
    )
    .await
    .into_response();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", parser.config.token).parse().unwrap(),
    );
    for _ in 0..2 {
        let response = ensure_pool_scope(
            State(parser.clone()),
            Path(chain.clone()),
            headers.clone(),
            request(good.clone()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }
    for (body,status)in [(json!({"pool_ids":["unknown"],"expected_online_generation":snapshot.reference.online_generation}).to_string(),StatusCode::NOT_FOUND),(json!({"pool_ids":[id,id],"expected_online_generation":snapshot.reference.online_generation}).to_string(),StatusCode::BAD_REQUEST),(json!({"pool_ids":[id],"expected_online_generation":snapshot.reference.online_generation+1}).to_string(),StatusCode::CONFLICT),("{\"pool_ids\":[],\"unknown\":true}".into(),StatusCode::BAD_REQUEST)]{let response=ensure_pool_scope(State(parser.clone()),Path(chain.clone()),headers.clone(),request(body)).await.into_response();assert_eq!(response.status(),status);}
    let directory = std::path::PathBuf::from(&parser.config.config.state.path);
    drop(parser);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn scope_receipt_keeps_actor_and_rejects_later_banks_or_writers() {
    let actor = Arc::new(tokio::sync::Mutex::new(()));
    let guard = actor.clone().try_lock_owned().unwrap();
    let held = spawn_owned_scope_recovery(guard, async { Ok(()) })
        .await
        .unwrap()
        .unwrap();
    assert!(actor.try_lock().is_err());
    let admission = ScopeAdmission {
        expected: crate::owner_baseline::snapshot(now_ms()).reference,
        deadline: tokio::time::Instant::now() + Duration::from_secs(1),
    };
    let mut expanded = admission.expected.clone();
    assert!(admission.permits_receipt(&expanded));
    expanded.online_generation += 1;
    expanded.journal_seq += 1;
    expanded.scope_hash = xone_domain::hash(&"expanded").unwrap();
    assert!(admission.permits_receipt(&expanded));
    let mut later = expanded.clone();
    later.block.number_or_slot += 1;
    assert!(!admission.permits_receipt(&later));
    expanded.writer_epoch += 1;
    assert!(!admission.permits_receipt(&expanded));
    drop(held);
    assert!(actor.try_lock().is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_http_waiter_cannot_release_actor_before_commit_result_settles() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let actor = Arc::new(tokio::sync::Mutex::new(()));
    let guard = actor.clone().try_lock_owned().unwrap();
    let entered = Arc::new(AtomicBool::new(false));
    let completed = Arc::new(AtomicBool::new(false));
    let inside = entered.clone();
    let done = completed.clone();
    let work = spawn_owned_scope_recovery(guard, async move {
        tokio::task::spawn_blocking(move || {
            inside.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            done.store(true, Ordering::SeqCst);
        })
        .await
        .unwrap();
        Ok(())
    });
    let waiter = tokio::spawn(async move {
        let _ = work.await;
    });
    while !entered.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    waiter.abort();
    let _ = waiter.await;
    assert!(
        actor.try_lock().is_err(),
        "actor released while commit continues"
    );
    while !completed.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    drop(
        tokio::time::timeout(Duration::from_secs(1), actor.lock())
            .await
            .unwrap(),
    );
}

pub(super) fn normal_yellowstone_config(label: &str) -> (ConfigSnapshot, std::path::PathBuf) {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    let path = std::env::temp_dir().join(format!(
        "xone-normal-{label}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    cfg.config.state.path = path.to_string_lossy().into();
    cfg.config.chains[0].confirmation_tag = "finalized".into();
    let stream = serde_json::from_value(json!({"endpoint":"http://127.0.0.1:1","source_id":"self-hosted",
        "proto_commit":"10f0af69d150637d8e3eaaf83b179d640988dd3c","allow_loopback_plaintext":true,
        "connect_timeout_ms":50,"idle_timeout_ms":100,"wal_ack_timeout_ms":1000,"reconnect_delay_ms":10,
        "max_frame_bytes":1048576,"max_wal_bytes":8388608,"max_wal_records":1000,"max_replay_records":100,
        "max_replay_slots":32,"max_stream_bytes":8388608,"max_stream_slots":32,"max_stream_updates":1024,
        "max_manifest_bytes":1048576,"max_catalog_pools":16,"manifest_directory":"missing-public-manifests","catalog_file":"missing-catalog.json"})).unwrap();
    cfg.config
        .yellowstone
        .insert(cfg.config.chains[0].key.clone(), stream);
    (cfg, path)
}

#[tokio::test]
async fn quote_head_waits_for_the_actual_skipped_slot_before_requiring_proof() {
    use std::task::{Context, Waker};
    let (mut cfg, path) = normal_yellowstone_config("quote-wait");
    cfg.token = "quote-head-fixture".into();
    let parser = Parser::new(cfg).unwrap();
    let key = "solana:localnet";
    let snapshot = crate::owner_baseline::snapshot(now_ms());
    let parent = snapshot.reference.block.number_or_slot;
    let chain = &parser.config.config.chains[0];
    let fence = crate::scope::Fence {
        chain_key: chain.key.clone(),
        chain_identity: chain.genesis_hash.clone(),
        owner: chain.owner_service.clone(),
        assignment: chain.assignment_version,
        generation: snapshot.reference.online_generation,
        canonical_epoch: snapshot.reference.canonical_epoch,
        writer_epoch: snapshot.reference.writer_epoch,
        adapter_version: snapshot.reference.adapter_set_hash.clone(),
        schema_version: snapshot.reference.schema_version.to_string(),
    };
    {
        let mut store = parser.stores[key].lock().unwrap();
        store.issue_embedded_scope(&fence, u64::MAX).unwrap();
        store.publish_baseline(snapshot).unwrap();
    }
    parser.check_owner_authority(chain, None).await.unwrap();
    for target in [parent + 2, parent + 5] {
        parser.stream_update(key, |s| {
            s.phase = "LIVE".into();
            s.session_committed = true;
            s.session_id = "session".into();
            s.published_bank_slot = Some(parent);
            s.complete_bank_slot = Some(parent);
        });
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer quote-head-fixture".parse().unwrap());
        headers.insert("x-xone-wait-bank-ms", "100".parse().unwrap());
        // Pin the LIVE read, then start publication before the owner check.
        let writer = parser.writers[key].lock().await;
        let mut request = Box::pin(quote_head(State(parser.clone()), headers, Path(key.into())));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        parser.stream_update(key, |s| {
            s.phase = "PUBLISHING_BANK".into();
            s.complete_bank_slot = Some(target);
        });
        drop(writer);
        let polled = request.as_mut().poll(&mut cx);
        assert!(polled.is_pending(), "target {target}: {polled:?}");
        assert_eq!(parser.bank_signals[key].receiver_count(), 1);
        // A different notification cannot authorize the pending slot.
        parser.stream_update(key, |s| {
            s.phase = "LIVE".into();
            s.complete_bank_slot = Some(target + 1);
            s.published_bank_slot = Some(target + 1);
        });
        assert_eq!(request.await.unwrap_err().1.0["error"], "CHAIN_NOT_READY");
    }
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn normal_yellowstone_start_is_cancellable_without_rpc_or_supplier_token() {
    let (cfg, path) = normal_yellowstone_config("red");
    let parser = Parser::new(cfg).unwrap();
    let result = parser.start().await;
    assert!(
        result.is_ok(),
        "normal stream service starts without falling back to RPC: {result:?}"
    );
    assert!(parser.current("solana:localnet").is_err());
    parser.close().await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}
