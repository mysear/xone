//! Count actual wake calls without depending on the executor's scheduling order.
use crate::{evm_snapshot::CHAIN, Api};
use futures_util::FutureExt;
use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};
use xone_domain::err;

fn single_slot() -> Api {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.api.quote_concurrency = 1;
    Api::new(config).unwrap()
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

#[derive(Default)]
struct Signal(AtomicUsize);

impl Wake for Signal {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl Signal {
    fn poll<F: Future>(self: &Arc<Self>, future: Pin<&mut F>) -> Poll<F::Output> {
        let waker = Waker::from(self.clone());
        future.poll(&mut Context::from_waker(&waker))
    }

    fn take(&self) -> usize {
        self.0.swap(0, Ordering::Relaxed)
    }
}

#[tokio::test]
async fn verified_followers_need_one_wake_each() {
    const COUNT: usize = 64;
    let api = single_slot();
    let cache = Mutex::new(None);
    let enter = || api.admit_quote(CHAIN, "verified", deadline(), true, &cache, |v| *v);
    let (_, mut permit) = enter().await.unwrap();
    let mut queue = VecDeque::new();
    for _ in 0..COUNT {
        let signal = Arc::<Signal>::default();
        // Each future represents a separate task. Don't charge all manual
        // polls against the budget of the single test task.
        let mut future = Box::pin(tokio::task::unconstrained(enter()));
        assert!(signal.poll(future.as_mut()).is_pending());
        queue.push_back((signal, future));
    }
    let mut wakes = 0;
    for round in 0..COUNT {
        *cache.lock().unwrap() = Some(round);
        drop(permit.take());
        let (signal, mut first) = queue.pop_front().unwrap();
        let notifications = signal.take();
        assert_ne!(notifications, 0, "oldest waiter was skipped");
        wakes += notifications;
        let Poll::Ready(Ok((hit, next))) = signal.poll(first.as_mut()) else {
            panic!("notified waiter failed admission");
        };
        assert_eq!(hit, Some(round));
        assert!(next.is_some(), "verification requires its own capacity");
        permit = next;
        // Run any other notified tasks before completing this verification.
        // A broadcast implementation forces them all to park again.
        for (signal, pending) in &mut queue {
            let notifications = signal.take();
            if notifications != 0 {
                wakes += notifications;
                assert!(signal.poll(pending.as_mut()).is_pending());
            }
        }
    }
    drop(permit);
    eprintln!("verified followers={COUNT} wakes={wakes}");
    assert_eq!(wakes, COUNT);
    assert_eq!(api.permits.available_permits(), 1);
}

#[tokio::test]
async fn cancelled_and_expired_successors_pass_admission_on() {
    let api = single_slot();
    let cache = Mutex::new(Some(42));
    let enter = |until| api.admit_quote(CHAIN, "verified", until, true, &cache, |v| *v);
    let (_, leader) = enter(deadline()).await.unwrap();
    let mut cancelled = Box::pin(enter(deadline()));
    let signal = Arc::<Signal>::default();
    assert!(signal.poll(cancelled.as_mut()).is_pending());
    let expiry = Instant::now() + Duration::from_millis(50);
    let mut expired = Box::pin(enter(expiry));
    let mut last = Box::pin(enter(deadline()));
    let next_signal = Arc::<Signal>::default();
    let last_signal = Arc::<Signal>::default();
    assert!(next_signal.poll(expired.as_mut()).is_pending());
    assert!(last_signal.poll(last.as_mut()).is_pending());
    drop(leader);
    assert_eq!(signal.take(), 1);
    drop(cancelled);
    assert_eq!(next_signal.take(), 1);
    // The selected successor misses its deadline before it can run.
    tokio::time::sleep_until(expiry.into()).await;
    assert_eq!(expired.await.err(), Some(err("BUDGET_EXHAUSTED")));
    assert_eq!(last_signal.take(), 1);
    let (hit, verification) = last.await.unwrap();
    assert_eq!(hit, Some(42));
    assert!(verification.is_some());
    drop(verification);
    assert_eq!(api.permits.available_permits(), 1);
}

#[tokio::test]
async fn pending_handoff_bounds_distinct_queues_without_blocking_fast_hits() {
    let api = single_slot();
    let cache = Mutex::new(());
    let miss = |key| api.admit_quote(CHAIN, key, deadline(), false, &cache, |_| None::<u64>);
    let (_, leader) = miss("A").await.unwrap();
    let mut waiter = Box::pin(miss("A"));
    let signal = Arc::<Signal>::default();
    assert!(signal.poll(waiter.as_mut()).is_pending());
    drop(leader);
    assert_eq!(signal.take(), 1);
    // Until the notified waiter runs, A owns a queue but no compute permit.
    assert_eq!(api.permits.available_permits(), 1);
    assert_eq!(miss("B").await.err(), Some(err("RATE_LIMITED")));
    assert_eq!(api.permits.available_permits(), 1);
    let (hit, permit) = api
        .admit_quote(CHAIN, "C", deadline(), false, &cache, |_| Some(73))
        .await
        .unwrap();
    assert_eq!(hit, Some(73));
    assert!(permit.is_none());
    drop(waiter);
    let (_, recovered) = miss("B").await.unwrap();
    assert!(recovered.is_some());
    drop(recovered);
    assert_eq!(api.permits.available_permits(), 1);
    assert_eq!(
        api.metrics
            .quote_chain_capacity_rejected
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        api.metrics
            .quote_global_capacity_rejected
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn fast_followers_retry_a_miss_then_share_the_published_hit() {
    let api = single_slot();
    let cache = Mutex::new(None);
    let enter = |key| api.admit_quote(CHAIN, key, deadline(), false, &cache, |v| *v);
    let (_, leader) = enter("fast").await.unwrap();
    let mut retry = Box::pin(enter("fast"));
    let mut last = Box::pin(enter("fast"));
    assert!(retry.as_mut().now_or_never().is_none());
    assert!(last.as_mut().now_or_never().is_none());
    drop(leader);
    let (miss, producer) = retry.await.unwrap();
    assert_eq!(miss, None);
    assert!(producer.is_some());
    assert_eq!(enter("other").await.err(), Some(err("RATE_LIMITED")));
    *cache.lock().unwrap() = Some(73);
    drop(producer);
    let (hit, permit) = last.await.unwrap();
    assert_eq!(hit, Some(73));
    assert!(permit.is_none());
    *cache.lock().unwrap() = None;
    let (_, other) = enter("other").await.unwrap();
    assert!(other.is_some());
    drop(other);
    assert_eq!(api.permits.available_permits(), 1);
}
