//! Coalesce only the same full request identity on the same chain.
//! Followers re-read the cache and run their own validity and evidence checks.
use super::*;
use std::sync::Weak;
use tokio::sync::OwnedMutexGuard;

// Leave one request budget for using a cache hit (e.g. reading its evidence).
// Keep the first half of short-lived quotes eligible even for longer budgets.
// This cutoff only selects hits; evidence remains valid until its original expiry.
pub(super) fn reuse_cutoff(clock_ms: u64, timeout_ms: u64, ttl_ms: u64) -> u64 {
    clock_ms.saturating_add(timeout_ms.min(ttl_ms / 2))
}

#[derive(Default)]
pub(super) struct Flights(Mutex<BTreeMap<String, Weak<Queue>>>);

// Field order matters. Return both permits before waking one duplicate which
// may need to verify a cache hit or retry a failed computation. The blocking
// worker also holds this guard until it exits, even if HTTP was cancelled.
pub(super) struct Permit {
    _capacity: quote_capacity::Capacity,
    _turn: OwnedMutexGuard<()>,
    _queue: Arc<Queue>,
}

struct Queue {
    flights: Arc<Flights>,
    key: String,
    turn: Arc<AsyncMutex<()>>,
}

impl Drop for Queue {
    fn drop(&mut self) {
        let mut active = self.flights.0.lock().unwrap_or_else(|e| e.into_inner());
        // A new arrival can replace an expired weak entry before we get here.
        if active
            .get(&self.key)
            .is_some_and(|q| std::ptr::eq(q.as_ptr(), self))
        {
            active.remove(&self.key);
        }
    }
}

impl Api {
    pub(super) async fn admit_quote<C, T>(
        &self,
        chain: &str,
        key: &str,
        deadline: Instant,
        verify_hit: bool,
        cache: &Mutex<C>,
        lookup: impl Fn(&C) -> Option<T>,
    ) -> Result<(Option<T>, Option<Arc<Permit>>)> {
        let flights = self
            .flights
            .get(chain)
            .ok_or_else(|| err("CHAIN_NOT_CONFIGURED"))?;
        let queue = {
            let _lookup = quote_metrics::Stage::CacheLookup.start();
            // Serialize first admission with cache publication. Never hold
            // either synchronous lock while waiting for a turn.
            let cache = cache.lock().map_err(|_| err("CACHE_LOCK"))?;
            let mut active = flights.0.lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
            if Instant::now() >= deadline {
                return Err(err("BUDGET_EXHAUSTED"));
            }
            if let Some(queue) = active.get(key).and_then(Weak::upgrade) {
                queue
            } else {
                let existing = lookup(&cache);
                if existing.is_some() && !verify_hit {
                    if self.quote_queue.is_some() {
                        drop(state_policy::take_reserved_capacity());
                    }
                    return Ok((existing, None));
                }
                let capacity = self.acquire_quote_capacity(chain)?;
                // A woken waiter may not yet have run. Bound these queues as
                // well, without charging a slot to unrelated FAST hits.
                let api = &self.config.config.api;
                let limit = api.quote_concurrency + api.quote_queue_capacity;
                if active.len() >= limit {
                    active.retain(|_, q| q.strong_count() > 0);
                    if active.len() >= limit {
                        self.metrics
                            .quote_chain_capacity_rejected
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(err("RATE_LIMITED"));
                    }
                }
                let turn = Arc::new(AsyncMutex::new(()));
                let guard = turn.clone().try_lock_owned().expect("new quote queue");
                let queue = Arc::new(Queue {
                    flights: flights.clone(),
                    key: key.to_owned(),
                    turn,
                });
                active.insert(key.to_owned(), Arc::downgrade(&queue));
                let permit = Permit {
                    _capacity: capacity,
                    _turn: guard,
                    _queue: queue,
                };
                return Ok((existing, Some(Arc::new(permit))));
            }
        };

        if self.quote_queue.is_some() {
            drop(state_policy::take_reserved_capacity());
        }
        let waiting = quote_metrics::Stage::Queue.start();
        // Tokio's FIFO mutex transfers a cancelled waiter's turn to the next
        // live waiter, including cancellation between wakeup and polling.
        let turn = tokio::time::timeout_at(deadline.into(), queue.turn.clone().lock_owned())
            .await
            .map_err(|_| err("BUDGET_EXHAUSTED"))?;
        drop(waiting);
        let _lookup = quote_metrics::Stage::CacheLookup.start();
        let cache = cache.lock().map_err(|_| err("CACHE_LOCK"))?;
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let existing = lookup(&cache);
        if existing.is_some() && !verify_hit {
            return Ok((existing, None));
        }
        let permit = Permit {
            _capacity: self.acquire_quote_capacity(chain)?,
            _turn: turn,
            _queue: queue,
        };
        Ok((existing, Some(Arc::new(permit))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evm_snapshot::CHAIN;
    use futures_util::FutureExt;

    fn api(slots: usize) -> Api {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.api.quote_concurrency = slots;
        Api::new(config).unwrap()
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn reuse_budget_preserves_half_of_short_ttls_and_cannot_wrap() {
        assert_eq!(reuse_cutoff(3_499, 1_500, 5_000), 4_999);
        assert_eq!(reuse_cutoff(3_500, 1_500, 5_000), 5_000);
        assert_eq!(reuse_cutoff(4_998, 1_500, 5_000), 6_498);
        assert_eq!(reuse_cutoff(20, 1_500, 101), 70);
        assert_eq!(reuse_cutoff(20, 1_500, 1), 20);
        assert_eq!(reuse_cutoff(u64::MAX - 1, 1_500, 5_000), u64::MAX);
    }

    #[tokio::test]
    async fn both_modes_refresh_near_expiry_and_reuse_the_new_entry() {
        let (mut config, snapshot, mut request) = cache_gc::tests::direct_v2_fixture();
        config.config.routing.quote_ttl_ms = 60_000;
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        let quote = |input: Value| {
            let api = &api;
            async move {
                if input["kind"] == "EXACT_OUT" {
                    api.quote_exact_out(serde_json::from_value(input).unwrap())
                        .await
                        .unwrap()
                } else {
                    api.quote(serde_json::from_value(input).unwrap())
                        .await
                        .unwrap()
                }
            }
        };
        for exact_out in [true, false] {
            let first = quote(request.clone()).await;
            let id = first["quoteId"].as_str().unwrap();
            // Advance only the lookup metadata to the refresh boundary. Leave
            // the original response untouched and ensure it remains retrievable.
            let boundary = now_ms() + api.config.config.api.quote_timeout_ms;
            if exact_out {
                api.exact_out_cache
                    .lock()
                    .unwrap()
                    .get_mut(id)
                    .unwrap()
                    .expires = boundary;
            } else {
                api.cache.lock().unwrap().get_mut(id).unwrap().expires = boundary;
            }
            // The plan identity includes millisecond time. Avoid a same-tick collision.
            tokio::time::sleep(Duration::from_millis(2)).await;
            let next = quote(request.clone()).await;
            assert_ne!(next["quoteId"], first["quoteId"]);
            assert_eq!(next["requestHash"], first["requestHash"]);
            assert_eq!(quote(request.clone()).await["quoteId"], next["quoteId"]);
            if exact_out {
                assert_eq!(api.exact_out_evidence(id).unwrap()["quote"], first);
                request["kind"] = "EXACT_IN".into();
                request["sellAmount"] = first["requiredSellAmount"].clone();
                request.as_object_mut().unwrap().remove("buyAmount");
                request.as_object_mut().unwrap().remove("maxSellAmount");
            } else {
                assert_eq!(*api.cache.lock().unwrap()[id].response, first);
            }
        }
    }

    #[tokio::test]
    async fn full_keys_run_independently_and_followers_recheck_verified_hits() {
        let api = api(3);
        let cache = Mutex::new(None::<u64>);
        let first = format!("{:064x}", 1);
        let other = format!("{:064x}", 2);
        let enter = |key| api.admit_quote(CHAIN, key, deadline(), true, &cache, |v| *v);
        let (miss, leader) = enter(&first).await.unwrap();
        assert!(miss.is_none());
        let (_, independent) = enter(&other).await.unwrap();
        assert_eq!(api.permits.available_permits(), 1);
        let mut duplicate = Box::pin(enter(&first));
        assert!(duplicate.as_mut().now_or_never().is_none());
        *cache.lock().unwrap() = Some(42);
        drop(leader);
        let (hit, verification) = duplicate.await.unwrap();
        assert_eq!(hit, Some(42));
        assert_eq!(api.permits.available_permits(), 1);
        let mut next = Box::pin(enter(&first));
        assert!(next.as_mut().now_or_never().is_none());
        drop(verification);
        let (hit, permit) = next.await.unwrap();
        assert_eq!(hit, Some(42));
        drop((permit, independent));
        assert_eq!(api.permits.available_permits(), 3);
        assert!(api.flights[CHAIN].0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_keeps_the_key_until_worker_exit_without_blocking_fast_hits() {
        let api = api(1);
        let cache = Mutex::new(());
        let enter = |key, until| api.admit_quote(CHAIN, key, until, false, &cache, |_| None::<u64>);
        let (_, leader) = enter("active", deadline()).await.unwrap();
        let worker = leader.clone();
        drop(leader);
        let mut cancelled = Box::pin(enter("active", deadline()));
        assert!(cancelled.as_mut().now_or_never().is_none());
        drop(cancelled);
        let short = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            enter("active", short).await.err(),
            Some(err("BUDGET_EXHAUSTED"))
        );
        assert_eq!(
            enter("other", deadline()).await.err(),
            Some(err("RATE_LIMITED"))
        );
        assert_eq!(api.flights[CHAIN].0.lock().unwrap().len(), 1);
        let (hit, permit) = api
            .admit_quote(CHAIN, "cached", deadline(), false, &cache, |_| Some(7))
            .await
            .unwrap();
        assert_eq!(hit, Some(7));
        assert!(permit.is_none());
        let mut retry = Box::pin(enter("active", deadline()));
        assert!(retry.as_mut().now_or_never().is_none());
        drop(worker);
        let (miss, next) = retry.await.unwrap();
        assert!(miss.is_none());
        assert_eq!(api.permits.available_permits(), 0);
        drop(next);
        assert_eq!(api.permits.available_permits(), 1);
        assert!(api.flights[CHAIN].0.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod contention;

#[cfg(test)]
mod concurrent_quote_evidence;
