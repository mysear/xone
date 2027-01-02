use super::*;
use crate::cache_gc::BackgroundTasks;
use tokio::sync::Notify;

#[derive(Default)]
struct Gate {
    ready: Notify,
    release: Notify,
}

fn running(finish: fn() -> Result<()>) -> (Api, Snapshot, [Value; 3], BackgroundTasks, Arc<Gate>) {
    let (mut config, bank, requests) = fixture(6, 4, 2000);
    config.config.api.quote_refresh_concurrency = 1;
    let mut api = install(config, &bank);
    let gate = Arc::new(Gate::default());
    let worker = gate.clone();
    api.refresh_before_publish = Some(Arc::new(move || {
        let worker = worker.clone();
        Box::pin(async move {
            worker.ready.notify_one();
            worker.release.notified().await;
            finish()
        })
    }));
    let mut tasks = BackgroundTasks(vec![]);
    api.start_quote_refresh(&mut tasks);
    (api, bank, requests, tasks, gate)
}

fn set_remaining(api: &Api, quote: &Value, remaining: u64) {
    let expires = now_ms() + api.config.config.api.quote_timeout_ms + remaining;
    let id = quote["quoteId"].as_str().unwrap();
    if quote["kind"] == "EXACT_OUT" {
        api.exact_out_cache.lock().unwrap().get_mut(id).unwrap().expires = expires;
    } else {
        api.cache.lock().unwrap().get_mut(id).unwrap().expires = expires;
    }
}

async fn warm(api: &Api, body: &Value) -> Value {
    let old = request(api, body).await.unwrap();
    // A plan with the same millisecond deadline has the same ID.
    let issued = old["validity"]["expiresAtMs"].as_u64().unwrap()
        - api.config.config.routing.quote_ttl_ms;
    tokio::time::timeout(Duration::from_secs(1), async {
        while now_ms() <= issued {
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    set_remaining(api, &old, 4000);
    assert_eq!(request(api, body).await.unwrap()["quoteId"], old["quoteId"]);
    assert_eq!(api.metrics.refresh_started.load(Ordering::Relaxed), 0);
    old
}

async fn trigger(api: &Api, body: &Value, old: &Value, gate: &Gate) {
    let hit = request(api, body).now_or_never().expect("hit waited").unwrap();
    assert_eq!(hit["quoteId"], old["quoteId"]);
    assert_eq!(api.metrics.refresh_started.load(Ordering::Relaxed), 1);
    tokio::time::timeout(Duration::from_secs(5), gate.ready.notified()).await.unwrap();
}

async fn idle(api: &Api) {
    let refresh = api.quote_refresh.as_ref().unwrap();
    let _slot = tokio::time::timeout(Duration::from_secs(5), refresh.slots.acquire())
        .await.unwrap().unwrap();
    assert_eq!(api.permits.available_permits(), 6);
    assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 5);
}

#[tokio::test]
async fn both_directions_refresh_in_the_background_and_keep_the_original_evidence() {
    for index in [0, 1] {
        let (api, _, bodies, _tasks, gate) = running(|| Ok(()));
        let body = &bodies[index];
        let old = warm(&api, body).await;
        trigger(&api, body, &old, &gate).await;
        let hit = request(&api, body).now_or_never().expect("joined refresh").unwrap();
        assert_eq!(hit["quoteId"], old["quoteId"]);
        gate.release.notify_one();
        idle(&api).await;
        let new = request(&api, body).await.unwrap();
        assert_ne!(new["quoteId"], old["quoteId"]);
        for key in [
            "requestHash", "sellAmount", "buyAmount", "requiredSellAmount", "grossBuyAmount",
            "minBuyAmount", "routes",
        ] {
            assert_eq!(new[key], old[key], "{key}");
        }
        let id = old["quoteId"].as_str().unwrap().to_owned();
        let Json(proof) = evidence(State(api.clone()), HeaderMap::new(), Path(id)).await.unwrap();
        assert_eq!(proof["quote"], old);
        assert_eq!(proof["expired"], false);
        let text = metrics(State(api.clone())).await;
        for (result, count) in [("started", 1.), ("published", 1.), ("failed", 0.), ("skipped", 0.)] {
            assert_eq!(metric(&text, &format!("xone_quote_refresh_total{{result=\"{result}\"}}")), count);
        }
        assert_eq!(metric(&text, "xone_quote_requests_total"), 5.);
        assert_eq!(metric(&text, "xone_quote_success_total"), 5.);
        assert_eq!(metric(&text, "xone_quote_mode_duration_seconds_count{verification=\"FAST\"}"), 5.);
        assert_eq!(metric(&text, "xone_quote_stage_duration_seconds_count{verification=\"FAST\",stage=\"search\"}"), 1.);
    }
}

#[tokio::test]
async fn beyond_cutoff_followers_join_refresh_and_only_recompute_after_failure() {
    let outcomes: [fn() -> Result<()>; 3] = [
        || Ok(()),
        || Err(err("BUDGET_EXHAUSTED")),
        || panic!("test refresh panic"),
    ];
    for (index, finish) in outcomes.into_iter().enumerate() {
        let fail = index != 0;
        let (api, _, [body, _, _], _tasks, gate) = running(finish);
        let old = warm(&api, &body).await;
        trigger(&api, &body, &old, &gate).await;
        set_remaining(&api, &old, 0);
        let mut follower = Box::pin(request(&api, &body));
        assert!(follower.as_mut().now_or_never().is_none());
        assert_eq!(api.permits.available_permits(), 5);
        gate.release.notify_one();
        idle(&api).await;
        let _held = (!fail).then(|| api.permits.try_acquire_many(6).unwrap());
        let next = follower.await.unwrap();
        assert_ne!(next["quoteId"], old["quoteId"]);
        assert_eq!(api.metrics.refresh_failed.load(Ordering::Relaxed), u64::from(fail));
        assert_eq!(api.metrics.refresh_published.load(Ordering::Relaxed), u64::from(!fail));
        assert_eq!(api.cache.lock().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn each_skipped_attempt_leaves_the_same_entry_eligible() {
    let (api, _, [body, other, _], _tasks, gate) = running(|| Ok(()));
    let old = warm(&api, &body).await;
    let skip = |count| {
        let hit = request(&api, &body).now_or_never().unwrap().unwrap();
        assert_eq!(hit["quoteId"], old["quoteId"]);
        assert_eq!(api.metrics.refresh_started.load(Ordering::Relaxed), 0);
        assert_eq!(api.metrics.refresh_skipped.load(Ordering::Relaxed), count);
    };
    let global = api.permits.try_acquire_many(4).unwrap();
    skip(1);
    drop(global);
    let local = api.chain_quote_permits[CHAIN].try_acquire_many(3).unwrap();
    skip(2);
    drop(local);
    let refresh = api.quote_refresh.as_ref().unwrap();
    let slot = refresh.slots.try_acquire().unwrap();
    skip(3);
    drop(slot);
    let reserved = refresh.tx.try_reserve().unwrap();
    skip(4);
    drop(reserved);

    // The waiter has its permit but has not resumed yet.
    let all = api.permits.try_acquire_many(6).unwrap();
    let mut waiter = Box::pin(request(&api, &other));
    assert!(waiter.as_mut().now_or_never().is_none());
    drop(all);
    assert_eq!(waiting(&api), 1);
    skip(5);
    drop(waiter);
    assert_eq!(waiting(&api), 0);
    assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), 0);
    assert_eq!(api.metrics.quote_chain_capacity_rejected.load(Ordering::Relaxed), 0);
    assert_eq!(api.metrics.rate_limited.load(Ordering::Relaxed), 0);
    // Exactly two permits must remain for both limits (six and five).
    let global = api.permits.try_acquire_many(3).unwrap();
    let local = api.chain_quote_permits[CHAIN].try_acquire_many(2).unwrap();
    trigger(&api, &body, &old, &gate).await;
    assert_eq!(api.permits.available_permits(), 2);
    assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 2);
    drop((global, local));
    gate.release.notify_one();
    idle(&api).await;
    assert_eq!(api.metrics.refresh_published.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn no_refresh_for_estimates_disabled_config_or_missing_worker() {
    let (api, _, [_, _, estimate], _tasks, _) = running(|| Ok(()));
    for _ in 0..3 {
        request(&api, &estimate).await.unwrap();
    }
    assert_eq!(api.metrics.refresh_started.load(Ordering::Relaxed), 0);
    for limit in [0, 1] {
        let (mut config, bank, [body, _, _]) = fixture(6, 4, 2000);
        config.config.api.quote_refresh_concurrency = limit;
        let mut api = install(config, &bank);
        if limit == 0 {
            let mut tasks = BackgroundTasks(vec![]);
            api.start_quote_refresh(&mut tasks);
            assert!(tasks.0.is_empty());
        }
        let old = warm(&api, &body).await;
        assert_eq!(request(&api, &body).await.unwrap()["quoteId"], old["quoteId"]);
        assert_eq!(api.metrics.refresh_started.load(Ordering::Relaxed), 0);
        assert_eq!(api.metrics.refresh_skipped.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test]
async fn changing_the_current_view_discards_an_already_computed_refresh() {
    let (api, bank, [_, body, _], _tasks, gate) = running(|| Ok(()));
    let old = warm(&api, &body).await;
    trigger(&api, &body, &old, &gate).await;
    let next = advance(&api, &bank, false);
    gate.release.notify_one();
    idle(&api).await;
    assert_eq!(api.metrics.refresh_failed.load(Ordering::Relaxed), 1);
    assert_eq!(api.exact_out_cache.lock().unwrap().len(), 1);
    assert_eq!(request(&api, &body).await.unwrap()["snapshotRef"], json!(next.reference));
}

#[tokio::test]
async fn full_cache_refresh_evicts_expired_or_unrelated_entries() {
    for expired in [true, false] {
        let (api, _, [body, _, _], _tasks, gate) = running(|| Ok(()));
        let old = warm(&api, &body).await;
        trigger(&api, &body, &old, &gate).await;
        let id = old["quoteId"].as_str().unwrap();
        let (_, capacity) = api.quote_cache_capacity();
        {
            let mut cache = api.cache.lock().unwrap();
            let mut entry = cache[id].clone();
            if expired {
                entry.expires = 0;
            } else {
                entry.request_hash = "unrelated".into();
                entry.expires -= 1;
            }
            cache.insert("oldest".into(), entry.clone());
            entry.expires = u64::MAX;
            entry.request_hash = "filler".into();
            for i in 2..capacity {
                cache.insert(i.to_string(), entry.clone());
            }
        }
        gate.release.notify_one();
        idle(&api).await;
        assert_eq!(api.metrics.refresh_published.load(Ordering::Relaxed), 1);
        assert_ne!(request(&api, &body).await.unwrap()["quoteId"], old["quoteId"]);
        let cache = api.cache.lock().unwrap();
        assert_eq!(cache.len(), capacity);
        assert!(!cache.contains_key("oldest"));
        assert!(cache.contains_key(id));
        cache.assert_index();
    }
}

#[tokio::test]
async fn full_cache_preserves_the_oldest_quote_and_does_not_retry_the_refresh() {
    let (api, _, [body, _, _], _tasks, gate) = running(|| Ok(()));
    let old = warm(&api, &body).await;
    trigger(&api, &body, &old, &gate).await;
    let (_, capacity) = api.quote_cache_capacity();
    {
        let mut cache = api.cache.lock().unwrap();
        let mut entry = cache[old["quoteId"].as_str().unwrap()].clone();
        entry.expires = u64::MAX;
        entry.request_hash = "unrelated".into();
        for i in 1..capacity {
            cache.insert(i.to_string(), entry.clone());
        }
    }
    gate.release.notify_one();
    idle(&api).await;
    assert_eq!(api.metrics.refresh_failed.load(Ordering::Relaxed), 1);
    assert_eq!(request(&api, &body).await.unwrap()["quoteId"], old["quoteId"]);
    assert_eq!(api.metrics.refresh_started.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn shutdown_or_cancellation_drops_blocked_refresh_and_returns_capacity() {
    for shutdown in [true, false] {
        let (api, _, [body, _, _], mut tasks, gate) = running(|| Ok(()));
        let old = warm(&api, &body).await;
        trigger(&api, &body, &old, &gate).await;
        if shutdown {
            tasks.stop().await;
        } else {
            drop(tasks);
        }
        idle(&api).await;
        assert_eq!(api.cache.lock().unwrap().len(), 1);
        assert_eq!(api.metrics.refresh_published.load(Ordering::Relaxed), 0);
    }
}
