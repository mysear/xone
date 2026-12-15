//! A quote may wait only for the same full request identity on the same chain.
//! Followers re-read the cache and run their own validity and evidence checks.
use super::*;
use std::sync::Weak;
use tokio::sync::OwnedMutexGuard;

#[derive(Default)]
pub(super) struct Flights(Mutex<BTreeMap<String, Weak<Queue>>>);

// Field order matters. Return both permits before waking one duplicate which
// may need to verify a cache hit or retry a failed computation. The blocking
// worker also holds this guard until it exits, even if HTTP was cancelled.
pub(super) struct Permit {
    _capacity: (OwnedSemaphorePermit, Option<OwnedSemaphorePermit>),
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
                    return Ok((existing, None));
                }
                let capacity = self.acquire_quote_capacity(chain)?;
                // A woken waiter may not yet have run. Bound these queues as
                // well, without charging a slot to unrelated FAST hits.
                let limit = self.config.config.api.quote_concurrency;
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

        let _queue = quote_metrics::Stage::Queue.start();
        // Tokio's FIFO mutex transfers a cancelled waiter's turn to the next
        // live waiter, including cancellation between wakeup and polling.
        let turn = tokio::time::timeout_at(deadline.into(), queue.turn.clone().lock_owned())
            .await
            .map_err(|_| err("BUDGET_EXHAUSTED"))?;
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
