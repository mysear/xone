//! Drive requests to individual handoff points before allowing any worker
//! to finish. A manual poll must not hide a lost wakeup.
use super::*;
use std::{future::Future, pin::Pin, task::{Context as TaskContext, Wake, Waker}};

#[derive(Default)]
struct Signal {
    woken: AtomicBool,
    locked: AtomicBool,
    probe: Option<Api>,
}

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        if let Some(api) = &self.probe {
            // Check synchronously during broadcast, before the caller can
            // drop a lock and before the blocked worker can publish.
            if api.cache.try_lock().is_err() || api.exact_out_cache.try_lock().is_err()
                || !api.flights[CHAIN].is_unlocked() || !api.estimate_flights.is_unlocked()
            {
                self.locked.store(true, Ordering::Relaxed);
            }
        }
        self.woken.store(true, Ordering::Relaxed);
    }
}

fn park(future: Pin<&mut impl Future>) -> Arc<Signal> {
    park_with_probe(future, None)
}

fn park_with_probe(future: Pin<&mut impl Future>, probe: Option<&Api>) -> Arc<Signal> {
    let signal = Arc::new(Signal { probe: probe.cloned(), ..Signal::default() });
    let waker = Waker::from(signal.clone());
    assert!(future.poll(&mut TaskContext::from_waker(&waker)).is_pending());
    signal
}

fn setup(multi: bool, capacity: usize) -> (Api, Snapshot, [Value; 3]) {
    let (mut config, bank, requests) = fixture(if multi { 2 } else { 1 }, capacity, 2000);
    if !multi {
        config.config.chains.retain(|chain| chain.key == CHAIN);
    }
    (install(config, &bank), bank, requests)
}

fn assert_idle(api: &Api) {
    let config = &api.config.config.api;
    assert_eq!(waiting(api), 0);
    assert_eq!(api.permits.available_permits(), config.quote_concurrency);
    for slots in api.chain_quote_permits.values() {
        assert_eq!(slots.available_permits(), config.quote_concurrency - 1);
    }
    api.quote_queue.as_ref().unwrap().assert_idle(config.quote_queue_capacity);
}

fn assert_outcomes(text: &str, expected: [u64; 5]) {
    for (result, count) in ["admitted", "joined", "timeout", "cancelled", "full"].into_iter().zip(expected) {
        let name = format!("xone_quote_compute_queue_total{{result=\"{result}\"}}");
        assert_eq!(metric(text, &name), count as f64, "{name}");
    }
}

#[test]
fn one_slot_and_one_calculation_on_all_four_paths_across_a_block() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        for multi in [false, true] {
            for index in 0..4 {
                let (api, bank, [input, out, estimate]) = setup(multi, 1);
                let mut estimate_out = out.clone();
                estimate_out.as_object_mut().unwrap().remove("caller");
                estimate_out.as_object_mut().unwrap().remove("recipient");
                let body = &[input, out, estimate, estimate_out][index];
                let held = api.acquire_quote_capacity(CHAIN).unwrap();
                let mut leader = Box::pin(request(&api, body));
                park(leader.as_mut());
                let mut followers = Vec::new();
                for _ in 0..5 {
                    let mut follower = Box::pin(request(&api, body));
                    let signal = park_with_probe(follower.as_mut(), Some(&api));
                    followers.push((follower, signal));
                }
                let next = advance(&api, &bank, false);
                // A new view changes the flight key but not the queue key.
                let mut last = Box::pin(request(&api, body));
                let signal = park_with_probe(last.as_mut(), Some(&api));
                followers.push((last, signal));
                assert_eq!(waiting(&api), 1);
                let mut other = body.clone();
                other["slippageBps"] = 51.into();
                assert_rejected(request(&api, &other).now_or_never().unwrap().unwrap_err());

                // Keep even a very fast estimate active until all subscribers join.
                let (start, ready) = tokio::sync::oneshot::channel();
                let (release, gate) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    start.send(()).unwrap();
                    gate.recv()
                });
                ready.await.unwrap();
                drop(held);
                park(leader.as_mut());
                assert_eq!(waiting(&api), 0);
                for (follower, signal) in followers.iter_mut().rev() {
                    assert!(signal.woken.load(Ordering::Relaxed), "follower was not woken");
                    assert!(!signal.locked.load(Ordering::Relaxed), "broadcast held a cache or flight lock");
                    park(follower.as_mut());
                }
                assert_eq!(waiting(&api), 0);
                if body.get("caller").is_none() {
                    assert_eq!(api.metrics.estimate_started.load(Ordering::Relaxed), 1);
                    assert_eq!(api.metrics.estimate_joined.load(Ordering::Relaxed), 6);
                }
                release.send(()).unwrap();
                blocker.await.unwrap().unwrap();
                let result = leader.await.unwrap();
                assert_eq!(result["snapshotRef"], json!(next.reference));
                assert!(result["grossBuyAmount"].is_string());
                for (follower, _) in followers.into_iter().rev() {
                    let value = follower.await.unwrap();
                    for key in ["snapshotRef", "quoteId", "grossBuyAmount", "requiredSellAmount", "sellAmount"] {
                        assert_eq!(value[key], result[key], "{key}");
                    }
                }
                let text = metrics(State(api.clone())).await;
                assert_outcomes(&text, [1, 6, 0, 0, 1]);
                assert_eq!(metric(&text, "xone_quote_compute_capacity_rejected_total{scope=\"process\"}"), if multi { 0. } else { 1. });
                assert_eq!(metric(&text, "xone_quote_compute_capacity_rejected_total{scope=\"chain\"}"), if multi { 1. } else { 0. });
                if body.get("caller").is_some() {
                    assert_eq!(metric(&text, "xone_quote_stage_duration_seconds_count{verification=\"FAST\",stage=\"search\"}"), 1.);
                }
                assert_idle(&api);
            }
        }
    });
}

async fn turn(api: &Api, chain: &str, key: &str) -> Result<Value> {
    api.quote_with_current_view_keyed(chain, Admission::Admin, None, || Ok(Some(key.into())), |_, _, _| async {
        let _permit = api.acquire_quote_capacity(chain)?;
        Ok(json!({}))
    }).await
}

#[derive(Clone, Copy)]
enum Exit {
    Cancel,
    Timeout,
    Assigned,
    ExpiredGrant,
}

#[tokio::test]
async fn fifo_successor_inherits_the_ticket_and_any_unpolled_grant() {
    for multi in [false, true] {
        for exit in [Exit::Cancel, Exit::Timeout, Exit::Assigned, Exit::ExpiredGrant] {
            let (api, _, _) = setup(multi, 3);
            let mut held = Some(api.acquire_quote_capacity(CHAIN).unwrap());
            let mut short = api.clone();
            let timeout = matches!(exit, Exit::Timeout | Exit::ExpiredGrant);
            if timeout {
                Arc::make_mut(&mut short.config).config.api.quote_queue_wait_ms = 20;
            }
            let mut leader = Box::pin(turn(&short, CHAIN, "group"));
            let mut later = Box::pin(turn(&api, CHAIN, "later"));
            let mut second = Box::pin(turn(&api, CHAIN, "group"));
            let mut third = Box::pin(turn(&api, CHAIN, "group"));
            park(leader.as_mut());
            park(later.as_mut());
            let successor = park(second.as_mut());
            park(third.as_mut());
            assert_eq!(waiting(&api), 2);
            match exit {
                Exit::Timeout => assert_eq!(leader.await.unwrap_err().0, "RATE_LIMITED"),
                Exit::Cancel => drop(leader),
                Exit::ExpiredGrant => {
                    // Let the budget expire without polling the leader. Its
                    // next poll can still take a ready permit from Tokio.
                    tokio::time::sleep(Duration::from_millis(short.config.config.api.quote_queue_wait_ms)).await;
                    drop(held.take());
                    assert_eq!(leader.now_or_never().unwrap().unwrap_err().0, "RATE_LIMITED");
                }
                Exit::Assigned => {
                    drop(held.take());
                    // On two levels this advances dispatch into assigned, without
                    // polling the representative that owns the earlier ticket.
                    park(later.as_mut());
                    drop(leader);
                }
            }
            assert!(successor.woken.load(Ordering::Relaxed));
            assert_eq!(waiting(&api), 2);
            if let Some(held) = held {
                let granted = park(second.as_mut());
                drop(held);
                assert!(granted.woken.load(Ordering::Relaxed), "stale semaphore waker");
            }
            // Neither a later ticket nor a later member can take this grant.
            park(later.as_mut());
            park(third.as_mut());
            drop(third);
            second.now_or_never().expect("lost the original ticket").unwrap();
            later.now_or_never().unwrap().unwrap();
            let timed_out = u64::from(timeout);
            assert_outcomes(&metrics(State(api.clone())).await, [2, 0, timed_out, 2 - timed_out, 0]);
            assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed)
                + api.metrics.quote_chain_capacity_rejected.load(Ordering::Relaxed), timed_out);
            assert_idle(&api);
        }
    }
}

#[tokio::test]
async fn unused_reservation_wakes_members_and_only_the_last_wait_outcome_counts() {
    let (api, _, _) = setup(false, 1);
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let mut first = true;
    let mut leader = Box::pin(api.quote_with_current_view_keyed(CHAIN, Admission::Admin, None,
        || Ok(Some("group".into())), |_, _, _| {
            let attempt = std::mem::take(&mut first);
            let api = &api;
            async move {
                if attempt {
                    let _permit = api.acquire_quote_capacity(CHAIN)?;
                }
                // On retry, fail before inspecting the flight or taking the grant.
                Err(err("NO_ROUTE"))
            }
        },
    ));
    let mut follower = Box::pin(turn(&api, CHAIN, "group"));
    park(leader.as_mut());
    let signal = park(follower.as_mut());
    drop(held);
    assert_eq!(leader.await.unwrap_err().0, "NO_ROUTE");
    assert!(signal.woken.load(Ordering::Relaxed));
    assert_idle(&api);
    let busy = api.acquire_quote_capacity(CHAIN).unwrap();
    park(follower.as_mut());
    assert_eq!(waiting(&api), 1);
    drop(busy);
    follower.await.unwrap();
    assert_outcomes(&metrics(State(api.clone())).await, [2, 0, 0, 0, 0]);
    assert_idle(&api);
}

#[tokio::test]
async fn a_subscriber_deadline_does_not_cancel_the_representative_or_reject_capacity() {
    let (api, _, _) = setup(false, 1);
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let mut leader = Box::pin(turn(&api, CHAIN, "same"));
    park(leader.as_mut());
    let mut short = api.clone();
    Arc::make_mut(&mut short.config).config.api.quote_timeout_ms = 20;
    assert_eq!(turn(&short, CHAIN, "same").await.unwrap_err().0, "BUDGET_EXHAUSTED");
    assert_eq!(waiting(&api), 1);
    drop(held);
    leader.await.unwrap();
    assert_outcomes(&metrics(State(api.clone())).await, [1, 0, 1, 0, 0]);
    assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), 0);
    assert_idle(&api);
}

#[tokio::test]
async fn matching_hash_on_distinct_chains_still_takes_two_slots() {
    let (api, _, _) = setup(true, 2);
    let other = install_second_chain(&api);
    let held = api.permits.clone().try_acquire_many_owned(2).unwrap();
    let mut a = Box::pin(turn(&api, CHAIN, "same"));
    let mut b = Box::pin(turn(&api, &other, "same"));
    park(a.as_mut());
    park(b.as_mut());
    assert_eq!(waiting(&api), 2);
    drop(held);
    a.await.unwrap();
    b.await.unwrap();
    assert_outcomes(&metrics(State(api.clone())).await, [2, 0, 0, 0, 0]);
    assert_idle(&api);
}

#[tokio::test]
async fn late_member_joins_until_registration_then_retries_a_failed_flight() {
    let (api, _, _) = setup(true, 1);
    let held = api.acquire_quote_capacity(CHAIN).unwrap();
    let cache = Mutex::new(());
    let register = tokio::sync::Notify::new();
    let finish = tokio::sync::Notify::new();
    let mut attempts = 0;
    let enter = |until| api.admit_quote(CHAIN, "flight", until, false, &cache, |_| None::<u64>);
    let key = || Ok(Some("group".into()));
    let mut leader = Box::pin(api.quote_with_current_view_keyed(CHAIN, Admission::Admin, None, key, |_, until, _| {
        attempts += 1;
        let reserved = attempts == 2;
        let (register, finish) = (&register, &finish);
        async move {
            if reserved {
                register.notified().await;
            }
            let (_, permit) = enter(until).await?;
            assert!(permit.is_some());
            finish.notified().await;
            Err(err("NO_ROUTE"))
        }
    }));
    park(leader.as_mut());
    drop(held);
    park(leader.as_mut());
    assert_eq!(api.chain_quote_permits[CHAIN].available_permits(), 0);
    assert_eq!(waiting(&api), 1);
    let mut follower = Box::pin(api.quote_with_current_view_keyed(CHAIN, Admission::Admin, None, key, |_, until, _| async move {
        let (_, permit) = enter(until).await?;
        assert!(permit.is_some());
        Ok(json!({"independent": true}))
    }));
    let signal = park(follower.as_mut());
    assert_eq!(waiting(&api), 1);
    register.notify_one();
    park(leader.as_mut());
    assert_eq!(waiting(&api), 0);
    assert!(signal.woken.load(Ordering::Relaxed));
    let retry = park(follower.as_mut());
    assert_eq!(waiting(&api), 0, "member missed the registered flight");
    finish.notify_one();
    assert_eq!(leader.await.unwrap_err().0, "NO_ROUTE");
    assert!(retry.woken.load(Ordering::Relaxed));
    assert_eq!(follower.await.unwrap()["independent"], true);
    assert_outcomes(&metrics(State(api.clone())).await, [1, 1, 0, 0, 0]);
    assert_idle(&api);
}

#[tokio::test]
async fn queue_key_is_lazy_for_direct_admission_cache_hits_and_disabled_queues() {
    for capacity in [0, 1] {
        let (config, bank, _) = fixture(1, capacity, if capacity == 0 { 0 } else { 2000 });
        let api = install(config, &bank);
        let cache = Mutex::new(None);
        let key = || -> Result<Option<String>> { panic!("unexpected queue key") };
        let run = || api.quote_with_current_view_keyed(CHAIN, Admission::Admin, None, key, |_, until, _| {
            let admission = api.admit_quote(CHAIN, "key", until, false, &cache, |hit| *hit);
            async move {
                let (hit, permit) = admission.await?;
                assert_eq!(hit.is_none(), permit.is_some());
                Ok(json!(hit))
            }
        });
        assert_eq!(run().await.unwrap(), Value::Null);
        let held = api.acquire_quote_capacity(CHAIN).unwrap();
        if capacity == 0 {
            assert_eq!(run().await.unwrap_err().0, "RATE_LIMITED");
        }
        *cache.lock().unwrap() = Some(42);
        assert_eq!(run().await.unwrap(), 42);
        drop(held);
        assert_outcomes(&metrics(State(api.clone())).await, [0; 5]);
        assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), u64::from(capacity == 0));
        if capacity != 0 {
            assert_idle(&api);
        }
    }
}
