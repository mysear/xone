//! Poll the actual handlers to the point of contention before releasing a
//! permit. No worker scheduling or request arrival order is inferred from time.
use super::*;
use crate::{cache_gc::tests::direct_v2_fixture, evm_snapshot::CHAIN};
use futures_util::FutureExt;

mod group;
mod refresh;

fn fixture(slots: usize, capacity: usize, wait_ms: u64) -> (ConfigSnapshot, Snapshot, [Value; 3]) {
    let (mut config, snapshot, out) = direct_v2_fixture();
    config.config.api.quote_concurrency = slots;
    config.config.api.quote_queue_capacity = capacity;
    config.config.api.quote_queue_wait_ms = wait_ms;
    config.config.routing.quote_ttl_ms = 60_000;
    let mut input = out.clone();
    input["kind"] = "EXACT_IN".into();
    input["sellAmount"] = "1000".into();
    input.as_object_mut().unwrap().remove("buyAmount");
    input.as_object_mut().unwrap().remove("maxSellAmount");
    let mut estimate = input.clone();
    estimate.as_object_mut().unwrap().remove("caller");
    estimate.as_object_mut().unwrap().remove("recipient");
    (config, snapshot, [input, out, estimate])
}

fn install(config: ConfigSnapshot, snapshot: &Snapshot) -> Api {
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    api
}

async fn request(api: &Api, body: &Value) -> std::result::Result<Value, HttpError> {
    let headers = HeaderMap::new();
    let bytes = Bytes::from(body.to_string());
    let Json(value) = if body["kind"] == "EXACT_OUT" {
        exact_out::quote(State(api.clone()), headers, bytes).await?
    } else {
        quote(State(api.clone()), headers, bytes).await?
    };
    Ok(value)
}

fn assert_rejected(error: HttpError) {
    assert_eq!(error.body, json!({"error":"RATE_LIMITED"}));
    let response = error.into_response();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "1");
}

fn waiting(api: &Api) -> u64 {
    api.metrics.quote_queue_waiting.load(Ordering::Relaxed)
}

fn metric(text: &str, key: &str) -> f64 {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("missing metric {key}"))
        .parse()
        .unwrap()
}

#[tokio::test]
async fn all_paths_resume_with_the_same_economics_and_one_admission() {
    let (config, bank, requests) = fixture(1, 4, 2000);
    let mut disabled = config.clone();
    disabled.config.api.quote_queue_capacity = 0;
    disabled.config.api.quote_queue_wait_ms = 0;
    let baseline = install(disabled, &bank);
    for body in requests {
        let api = install(config.clone(), &bank);
        let expected = request(&baseline, &body).await.unwrap();
        let held = api.acquire_quote_capacity(CHAIN).unwrap();
        let mut queued = Box::pin(request(&api, &body));
        assert!(queued.as_mut().now_or_never().is_none());
        let text = metrics(State(api.clone())).await;
        assert_eq!(metric(&text, "xone_quote_compute_queue_waiting"), 1.);
        drop(held);
        let actual = queued.await.unwrap();
        assert!(actual["grossBuyAmount"].is_string());
        for key in [
            "kind", "requestHash", "snapshotRef", "sellAmount", "requiredSellAmount",
            "grossBuyAmount", "minBuyAmount", "routes", "economicPolicyHash",
        ] {
            assert_eq!(actual[key], expected[key], "{key}");
        }
        assert_eq!(api.permits.available_permits(), 1);
        let text = metrics(State(api.clone())).await;
        assert_eq!(metric(&text, "xone_quote_compute_queue_waiting"), 0.);
        for result in ["admitted", "timeout", "cancelled", "full"] {
            let key = format!("xone_quote_compute_queue_total{{result=\"{result}\"}}");
            assert_eq!(metric(&text, &key), if result == "admitted" { 1. } else { 0. });
        }
        for scope in ["process", "chain"] {
            let key = format!("xone_quote_compute_capacity_rejected_total{{scope=\"{scope}\"}}");
            assert_eq!(metric(&text, &key), 0.);
        }
    }
}

#[tokio::test]
async fn fifo_even_if_newcomers_are_polled_before_woken_waiters() {
    let (config, bank, [input, out, estimate]) = fixture(1, 8, 2000);
    let api = install(config, &bank);
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let mut first = Box::pin(request(&api, &out));
    let mut second = Box::pin(request(&api, &estimate));
    assert!(first.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 2);
    drop(held);
    let mut last = Box::pin(request(&api, &input));
    assert!(last.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 3);
    first.await.unwrap();
    assert!(last.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 2);
    second.await.unwrap();
    last.await.unwrap();
    assert_eq!(waiting(&api), 0);
    assert_eq!(api.metrics.quote_queue_admitted.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn full_is_immediate_and_timeout_charges_only_queue_time() {
    let (mut config, bank, requests) = fixture(1, 1, 80);
    config.config.chains.retain(|chain| chain.key == CHAIN);
    for body in requests {
        let api = install(config.clone(), &bank);
        let _held = api.acquire_quote_capacity(CHAIN).unwrap();
        let started = Instant::now();
        let mut queued = Box::pin(request(&api, &body));
        assert!(queued.as_mut().now_or_never().is_none());
        assert_eq!(waiting(&api), 1);
        let mut different = body.clone();
        different["slippageBps"] = 51.into();
        assert_rejected(request(&api, &different).now_or_never().unwrap().unwrap_err());
        assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), 1);
        assert_rejected(queued.await.unwrap_err());
        assert!((75..500).contains(&started.elapsed().as_millis()));
        let text = metrics(State(api.clone())).await;
        assert_eq!(metric(&text, "xone_quote_compute_queue_total{result=\"full\"}"), 1.);
        assert_eq!(metric(&text, "xone_quote_compute_queue_total{result=\"timeout\"}"), 1.);
        assert_eq!(metric(&text, "xone_quote_compute_capacity_rejected_total{scope=\"process\"}"), 2.);
        assert_eq!(metric(&text, "xone_quote_stage_duration_seconds_count{verification=\"FAST\",stage=\"queue\"}"), 1.);
        assert!(metric(&text, "xone_quote_stage_duration_seconds_sum{verification=\"FAST\",stage=\"queue\"}") >= 0.075);
        assert_eq!(waiting(&api), 0);
    }
}

#[tokio::test]
async fn cancellation_restores_queue_space_and_both_permits() {
    let (config, bank, requests) = fixture(2, 1, 2000);
    for body in requests {
        let api = install(config.clone(), &bank);
        let held = api.permits.clone().try_acquire_many_owned(2).unwrap();
        let mut queued = Box::pin(request(&api, &body));
        assert!(queued.as_mut().now_or_never().is_none());
        assert_eq!(waiting(&api), 1);
        assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 0);
        drop(queued);
        assert_eq!(waiting(&api), 0);
        assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 1);
        assert_eq!(api.permits.available_permits(), 0);
        let mut next = Box::pin(request(&api, &body));
        assert!(next.as_mut().now_or_never().is_none());
        assert_eq!(waiting(&api), 1);
        drop(held);
        next.await.unwrap();
        assert_eq!(api.permits.available_permits(), 2);
        assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 1);
        let text = metrics(State(api.clone())).await;
        assert_eq!(metric(&text, "xone_quote_compute_queue_total{result=\"cancelled\"}"), 1.);
    }
}

fn publish(api: &Api, snapshot: &Snapshot, kind: &str) {
    api.replica.apply(Record {
        kind: kind.into(),
        reference: snapshot.reference.clone(),
        record_id: hash(&snapshot.reference).unwrap(),
        payload_hash: hash(&snapshot.pools).unwrap(),
        pools: snapshot.pools.clone(),
        normalized_facts: None,
    }).unwrap();
}

fn advance(api: &Api, snapshot: &Snapshot, reorg: bool) -> Snapshot {
    let mut next = snapshot.clone();
    if reorg {
        next.reference.canonical_epoch += 1;
        next.reference.journal_seq += 1;
        publish(api, &next, "REORG_BEGIN");
    } else {
        next.reference.block.number_or_slot += 1;
        next.reference.block.parent_hash = snapshot.reference.block.hash.clone();
    }
    next.reference.journal_seq += 1;
    next.reference.block.hash = format!("0x{:064x}", 12345);
    for pool in &mut next.pools {
        let swap = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
        swap.bank_block_number = next.reference.block.number_or_slot;
        swap.bank_block_hash = next.reference.block.hash.clone();
    }
    publish(api, &next, if reorg { "REORG_COMMIT" } else { "BLOCK_COMMIT" });
    next
}

#[tokio::test]
async fn wait_releases_view_and_restarts_on_new_block_or_reorg() {
    let (config, bank, requests) = fixture(1, 4, 2000);
    for body in requests {
        for reorg in [false, true] {
            let api = install(config.clone(), &bank);
            let held = api.acquire_quote_capacity(CHAIN).unwrap();
            let old = Arc::downgrade(&api.replica.view(CHAIN).unwrap());
            let before = old.strong_count();
            let mut queued = Box::pin(request(&api, &body));
            assert!(queued.as_mut().now_or_never().is_none());
            assert_eq!(waiting(&api), 1);
            assert_eq!(old.strong_count(), before, "queued request retained the old view");
            let next = advance(&api, &bank, reorg);
            assert!(old.upgrade().is_none());
            drop(held);
            let response = queued.await.unwrap();
            assert_eq!(response["snapshotRef"], json!(next.reference));
        }
    }
}

#[tokio::test]
async fn cache_hit_returns_reserved_slot_before_the_attempt_finishes() {
    let (config, bank, _) = fixture(1, 4, 2000);
    let api = install(config, &bank);
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let cache = Mutex::new(None);
    let mut queued = Box::pin(api.quote_with_current_view(CHAIN, Admission::Admin, None, |_, until, _| {
        let (api, cache) = (&api, &cache);
        async move {
            let (hit, permit) = api.admit_quote(CHAIN, "cache", until, false, cache, |v| *v).await?;
            assert_eq!(hit, Some(7));
            assert!(permit.is_none());
            // A release at task-local scope exit would be too late.
            assert_eq!(api.permits.available_permits(), 1);
            Ok(json!({}))
        }
    }));
    assert!(queued.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 1);
    *cache.lock().unwrap() = Some(7);
    drop(held);
    queued.await.unwrap();
}

#[tokio::test]
async fn cache_hit_reuses_the_quote_published_while_waiting() {
    let (mut config, bank, [input, out, _]) = fixture(2, 4, 2000);
    config.config.chains.retain(|chain| chain.key == CHAIN);
    for body in [input, out] {
        let api = install(config.clone(), &bank);
        let held = api.permits.clone().try_acquire_many_owned(2).unwrap();
        let mut queued = Box::pin(request(&api, &body));
        assert!(queued.as_mut().now_or_never().is_none());
        assert_eq!(waiting(&api), 1);
        drop(held);
        // One permit is reserved for the unpolled waiter, the other can
        // run a producer to completion before the waiter rechecks the cache.
        let leader = request(&api, &body).await.unwrap();
        let hit = queued.await.unwrap();
        assert!(leader["quoteId"].is_string());
        assert_eq!(hit["quoteId"], leader["quoteId"]);
        assert_eq!(api.permits.available_permits(), 2);
        assert_eq!(api.metrics.quote_queue_admitted.load(Ordering::Relaxed), 1);
    }
}

#[test]
fn joining_an_active_flight_releases_the_queued_permit_before_waiting() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (mut config, bank, requests) = fixture(2, 4, 2000);
        config.config.chains.retain(|chain| chain.key == CHAIN);
        for body in requests {
            let api = install(config.clone(), &bank);
            // Occupy the sole blocking worker, so the leader registers but
            // cannot publish until both followers have joined.
            let (release, gate) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || gate.recv());
            let held = api.permits.clone().try_acquire_many_owned(2).unwrap();
            let mut queued = Box::pin(request(&api, &body));
            assert!(queued.as_mut().now_or_never().is_none());
            assert_eq!(waiting(&api), 1);
            drop(held);
            let mut leader = Box::pin(request(&api, &body));
            assert!(leader.as_mut().now_or_never().is_none());
            assert_eq!(api.permits.available_permits(), 0);
            let mut follower = Box::pin(request(&api, &body));
            assert!(follower.as_mut().now_or_never().is_none());
            assert_eq!(waiting(&api), 1);
            assert!(queued.as_mut().now_or_never().is_none());
            assert_eq!(waiting(&api), 0);
            assert_eq!(api.permits.available_permits(), 1);
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            let original = leader.await.unwrap();
            for shared in [follower.await.unwrap(), queued.await.unwrap()] {
                assert_eq!(shared["quoteId"], original["quoteId"]);
                assert_eq!(shared["grossBuyAmount"], original["grossBuyAmount"]);
            }
            if body.get("caller").is_none() {
                assert_eq!(api.metrics.estimate_started.load(Ordering::Relaxed), 1);
                assert_eq!(api.metrics.estimate_joined.load(Ordering::Relaxed), 2);
            }
            assert_eq!(api.permits.available_permits(), 2);
        }
    });
}

#[tokio::test]
async fn woken_same_key_follower_can_queue_after_a_failed_leader() {
    let (config, bank, _) = fixture(1, 1, 2000);
    let api = install(config, &bank);
    let cache = Mutex::new(());
    let enter = |until| api.admit_quote(CHAIN, "same", until, false, &cache, |_| None::<u64>);
    let (_, leader) = enter(Instant::now() + Duration::from_secs(5)).await.unwrap();
    let mut follower = Box::pin(api.quote_with_current_view(CHAIN, Admission::Admin, None, |_, until, _| {
        let admission = enter(until);
        async move {
            let (_, permit) = admission.await?;
            assert!(permit.is_some());
            Ok(json!({}))
        }
    }));
    assert!(follower.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 0);
    drop(leader);
    // The old key still has one woken follower. Its entry must not prevent
    // admission of a different key at concurrency one.
    let (_, held) = api.admit_quote(
        CHAIN, "other", Instant::now() + Duration::from_secs(5), false, &cache, |_| None::<u64>,
    ).await.unwrap();
    assert!(follower.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 1);
    drop(held);
    follower.await.unwrap();
    assert_eq!(api.permits.available_permits(), 1);
}

#[tokio::test]
async fn unrelated_rate_limit_never_waits_even_if_all_compute_slots_are_busy() {
    let (config, bank, _) = fixture(1, 4, 2000);
    let api = install(config, &bank);
    let _held = api.acquire_quote_capacity(CHAIN).unwrap();
    let error = api.quote_with_current_view(CHAIN, Admission::Admin, None, |_, _, _| async {
        Err(err("RATE_LIMITED"))
    }).now_or_never().unwrap().unwrap_err();
    assert_eq!(error.0, "RATE_LIMITED");
    assert_eq!(waiting(&api), 0);
    assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn tenant_quota_does_not_queue_or_recharge_after_admission() {
    let (mut config, bank, [input, _, _]) = fixture(1, 4, 2000);
    config.token = "quote-queue-test-admin-credential".into();
    config.config.api.auth_token = config.token.clone();
    let token = "quote-queue-test-tenant-credential";
    config.config.api.tenants.insert("queue-test".into(), xone_config::TenantPolicy {
        auth_token: token.into(),
        allowed_chains: vec![CHAIN.into()],
        allowed_sources: vec![bank.source.clone()],
        allowed_liquidity_sources: vec!["local-amm".into()],
        allowed_modes: vec!["EXACT_IN".into()],
        allowed_verifications: vec!["FAST".into()],
        quote_requests_per_minute: 1,
        quote_mode_requests_per_minute: None,
        simulation_requests_per_minute: 1,
    });
    let api = install(config, &bank);
    let mut headers = HeaderMap::new();
    headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
    let run = || quote(State(api.clone()), headers.clone(), Bytes::from(input.to_string()));
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let mut first = Box::pin(run());
    assert!(first.as_mut().now_or_never().is_none());
    drop(held);
    assert!(first.await.unwrap().0["quoteId"].is_string());
    // Allow one minute rollover. The first success has populated the cache,
    // so a new quota window can yield one more immediate success.
    let rejected = match run().now_or_never().unwrap() {
        Ok(_) => run().now_or_never().unwrap().unwrap_err(),
        Err(error) => error,
    };
    assert_eq!(rejected.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(rejected.quota_retry_after_secs.is_some());
    assert_eq!(waiting(&api), 0);
    assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), 0);
    assert_eq!(api.metrics.quote_queue_admitted.load(Ordering::Relaxed), 1);

    // Refresh the source label under the same reference while another
    // tenant attempt waits. No access to the new view is authorized.
    let principal = api.principal(&headers).unwrap();
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let mut queued = Box::pin(api.quote_with_current_view(CHAIN, principal, None, |_, _, _| async {
        let _permit = api.acquire_quote_capacity(CHAIN)?;
        Ok(json!({}))
    }));
    assert!(queued.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 1);
    let mut replacement = bank;
    replacement.source = "different-owner-source".into();
    api.replica.restore_owner_checkpoint(replacement).unwrap();
    drop(held);
    assert_eq!(queued.await.unwrap_err().0, "TENANT_POLICY_DENIED");
    assert_eq!(api.permits.available_permits(), 1);
}

fn install_second_chain(api: &Api) -> String {
    let solana: Snapshot = serde_json::from_str(
        include_str!("../../../test/fixtures/solana/baseline.json")
    ).unwrap();
    let other = solana.reference.block.chain_key.clone();
    api.replica.install_baseline(solana).unwrap();
    other
}

#[tokio::test]
async fn chain_limit_reserves_queue_space_and_a_compute_slot_for_other_chains() {
    let (config, bank, requests) = fixture(2, 4, 2000);
    let api = install(config, &bank);
    let other = install_second_chain(&api);
    let first_chain = api.acquire_quote_capacity(CHAIN).unwrap();
    let mut queued = Vec::new();
    for body in &requests {
        let mut attempt = Box::pin(request(&api, body));
        assert!(attempt.as_mut().now_or_never().is_none());
        queued.push(attempt);
    }
    assert_eq!(waiting(&api), 3);
    let mut different = requests[0].clone();
    different["sellAmount"] = "1001".into();
    assert_rejected(request(&api, &different).now_or_never().unwrap().unwrap_err());
    assert_eq!(api.metrics.quote_chain_capacity_rejected.load(Ordering::Relaxed), 1);
    let second_chain = api.acquire_quote_capacity(&other).unwrap();
    let mut next = Box::pin(api.quote_with_current_view(&other, Admission::Admin, None, |_, _, _| async {
        let _permit = api.acquire_quote_capacity(&other)?;
        Ok(json!({}))
    }));
    assert!(next.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 4);
    drop(second_chain);
    next.await.unwrap();
    assert_eq!(waiting(&api), 3);
    drop(first_chain);
    for attempt in queued {
        attempt.await.unwrap();
    }
    assert_eq!(waiting(&api), 0);
    assert_eq!(api.permits.available_permits(), 2);
    assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 1);
}

#[tokio::test]
async fn cross_chain_newcomer_cannot_take_a_woken_waiters_global_slot() {
    let (config, bank, [input, _, _]) = fixture(3, 8, 2000);
    for cancel in [false, true] {
        let api = install(config.clone(), &bank);
        let other = install_second_chain(&api);
        let a1 = api.acquire_quote_capacity(CHAIN).unwrap();
        let a2 = api.acquire_quote_capacity(CHAIN).unwrap();
        let b1 = api.acquire_quote_capacity(&other).unwrap();
        let mut a3 = Box::pin(request(&api, &input));
        assert!(a3.as_mut().now_or_never().is_none());
        assert_eq!(waiting(&api), 1);
        drop(a1);
        // Both layers are now eligible for A3. Poll B2 before A3 gets CPU
        // time to move from the chain semaphore to the global semaphore.
        let mut b2 = Box::pin(api.quote_with_current_view(&other, Admission::Admin, None, |_, _, _| async {
            let _permit = api.acquire_quote_capacity(&other)?;
            Ok(json!({}))
        }));
        assert!(b2.as_mut().now_or_never().is_none());
        if cancel {
            drop(a3);
            assert_eq!(api.metrics.quote_queue_cancelled.load(Ordering::Relaxed), 1);
        } else {
            a3.await.unwrap();
        }
        b2.await.unwrap();
        assert_eq!(waiting(&api), 0);
        assert_eq!(api.permits.available_permits(), 1);
        drop((a2, b1));
        assert_eq!(api.permits.available_permits(), 3);
        assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 2);
        assert_eq!(api.chain_quote_permits[&other].available_permits(), 2);
    }
}

#[tokio::test]
async fn globally_queued_chain_can_run_while_an_older_chain_is_still_full() {
    let (config, bank, [input, _, _]) = fixture(3, 8, 2000);
    let api = install(config, &bank);
    let other = install_second_chain(&api);
    let a1 = api.acquire_quote_capacity(CHAIN).unwrap();
    let _a2 = api.acquire_quote_capacity(CHAIN).unwrap();
    let b1 = api.acquire_quote_capacity(&other).unwrap();
    let mut a3 = Box::pin(request(&api, &input));
    assert!(a3.as_mut().now_or_never().is_none());
    let mut b2 = Box::pin(api.quote_with_current_view(&other, Admission::Admin, None, |_, _, _| async {
        let _permit = api.acquire_quote_capacity(&other)?;
        Ok(json!({}))
    }));
    assert!(b2.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 2);
    drop(b1);
    b2.await.unwrap();
    assert_eq!(waiting(&api), 1);
    drop(a1);
    a3.await.unwrap();
    assert_eq!(waiting(&api), 0);
}

#[tokio::test]
async fn fifo_survives_reverse_polling_during_chain_to_global_handoff() {
    let (config, bank, [input, out, estimate]) = fixture(3, 8, 2000);
    let api = install(config, &bank);
    let chain = api.chain_quote_permits[CHAIN].clone().try_acquire_many_owned(2).unwrap();
    let _busy = api.permits.clone().try_acquire_many_owned(2).unwrap();
    let process = api.permits.clone().try_acquire_owned().unwrap();
    let mut first = Box::pin(request(&api, &input));
    let mut second = Box::pin(request(&api, &out));
    let mut third = Box::pin(request(&api, &estimate));
    assert!(first.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());
    drop(chain);
    assert!(third.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());
    assert!(first.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 3);
    drop(process);
    // The first available permit must go to the first caller even when
    // the second poll after wakeup happens in the opposite order.
    assert!(second.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 3);
    first.await.unwrap();
    second.await.unwrap();
    third.await.unwrap();
    assert_eq!(api.metrics.quote_queue_admitted.load(Ordering::Relaxed), 3);
}

#[tokio::test]
async fn refresh_has_its_own_retry_but_shares_progress_deadline_and_wait_budget() {
    let (config, bank, _) = fixture(1, 2, 500);
    let api = install(config, &bank);
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let blocker = Mutex::new(None);
    let mut deadlines = Vec::new();
    let mut attempt = Box::pin(api.quote_with_current_view(CHAIN, Admission::Admin, None, |_, until, _| {
        deadlines.push(until);
        let (api, bank, blocker) = (&api, &bank, &blocker);
        let index = deadlines.len();
        async move {
            let counter = state_policy::quote_traversal_counter().unwrap();
            assert_eq!(counter.load(Ordering::Relaxed), if index <= 2 { 0 } else { 9 });
            let permit = api.acquire_quote_capacity(CHAIN)?;
            assert_eq!(index, 2);
            counter.store(9, Ordering::Relaxed);
            advance(api, bank, false);
            *blocker.lock().unwrap() = Some(permit);
            Err(err("QUOTE_STATE_CHANGED"))
        }
    }));
    assert!(attempt.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 1);
    // Consume a known part of the first wait before forcing the refresh.
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(held);
    assert!(attempt.as_mut().now_or_never().is_none());
    assert_eq!(waiting(&api), 1);
    let second = Instant::now();
    assert!(blocker.lock().unwrap().is_some(), "first wait did not acquire capacity");
    assert_eq!(attempt.await.unwrap_err().0, "RATE_LIMITED");
    assert!(second.elapsed() < Duration::from_millis(400));
    assert_eq!(deadlines, vec![deadlines[0]; 3]);
    assert_eq!(api.metrics.refresh_retries.load(Ordering::Relaxed), 1);
    // A single request first acquired a permit, then timed out on retry.
    assert_eq!(api.metrics.quote_queue_admitted.load(Ordering::Relaxed), 0);
    assert_eq!(api.metrics.quote_queue_timeout.load(Ordering::Relaxed), 1);
    assert_eq!(waiting(&api), 0);
}

#[tokio::test]
async fn overall_deadline_takes_priority_over_queue_timeout() {
    let (mut config, bank, _) = fixture(1, 1, 100);
    config.config.api.quote_timeout_ms = 200;
    let api = install(config, &bank);
    let _held = api.acquire_quote_capacity(CHAIN).unwrap();
    let error = api.quote_with_current_view(CHAIN, Admission::Admin, None, |_, until, _| {
        let api = &api;
        async move {
            tokio::time::sleep_until((until - Duration::from_millis(50)).into()).await;
            let _permit = api.acquire_quote_capacity(CHAIN)?;
            Ok(json!({}))
        }
    }).await.unwrap_err();
    assert_eq!(error.0, "BUDGET_EXHAUSTED");
    assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), 0);
    assert_eq!(waiting(&api), 0);
}
