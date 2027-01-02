//! Quote computation has a nonblocking admission path inside flight locks.
//! Only the outer view loop may wait, after dropping the failed attempt.
use super::*;
mod dispatch;

// Return the chain slot before the global slot can be claimed.
pub(super) struct Capacity {
    _chain: Option<OwnedSemaphorePermit>,
    _global: OwnedSemaphorePermit,
}

#[derive(Clone, Copy)]
pub(super) enum Scope {
    Chain,
    Process,
}

impl Scope {
    fn reject(self, metrics: &Metrics) -> xone_domain::Error {
        let counter = match self {
            Self::Chain => &metrics.quote_chain_capacity_rejected,
            Self::Process => &metrics.quote_global_capacity_rejected,
        };
        counter.fetch_add(1, Ordering::Relaxed);
        err("RATE_LIMITED")
    }
}

pub(super) struct Queue {
    slots: Semaphore,
    chains: BTreeMap<String, Semaphore>,
    dispatch: Mutex<dispatch::Dispatch>,
}

impl Queue {
    pub(super) fn new(config: &ConfigSnapshot) -> Option<Arc<Self>> {
        let capacity = config.config.api.quote_queue_capacity;
        if capacity == 0 {
            return None;
        }
        let mut chains = BTreeMap::new();
        if config.config.chains.len() > 1 {
            let limit = (capacity - (capacity / 4).max(1)).max(1);
            for chain in &config.config.chains {
                chains.insert(chain.key.clone(), Semaphore::new(limit));
            }
        }
        Some(Arc::new(Self { slots: Semaphore::new(capacity), chains, dispatch: Mutex::default() }))
    }
}

struct Waiting<'a> {
    metrics: &'a Metrics,
    outcome: &'a AtomicU64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.metrics.quote_queue_waiting.fetch_sub(1, Ordering::Relaxed);
        self.outcome.fetch_add(1, Ordering::Relaxed);
    }
}

impl Api {
    pub(super) fn try_refresh_capacity(&self, chain: &str) -> Option<Capacity> {
        let config = &self.config.config.api;
        let local = self.chain_quote_permits.get(chain);
        let queue = self.quote_queue.as_ref();
        // Never bypass a dispatch handoff or wait for its lock.
        let _dispatch = match (queue, local) {
            (Some(queue), Some(_)) => Some(queue.dispatch.try_lock().ok()?),
            _ => None,
        };
        let spare = |needed: usize| {
            queue.is_none_or(|q| q.slots.available_permits() == config.quote_queue_capacity)
                && self.permits.available_permits() >= config.quote_concurrency.div_ceil(4) + needed
                && local.is_none_or(|slots| {
                    slots.available_permits() >= (config.quote_concurrency - 1).div_ceil(4) + needed
                })
        };
        if !spare(1) {
            return None;
        }
        let chain = local.map(|slots| slots.clone().try_acquire_owned()).transpose().ok()?;
        let global = self.permits.clone().try_acquire_owned().ok()?;
        spare(0).then_some(Capacity { _chain: chain, _global: global })
    }

    pub(super) fn acquire_quote_capacity(&self, chain: &str) -> Result<Capacity> {
        let blocked = |scope: Scope| {
            if self.quote_queue.is_some() && state_policy::mark_capacity_blocked(scope) {
                err("RATE_LIMITED")
            } else {
                scope.reject(&self.metrics)
            }
        };
        if let Some(queue) = &self.quote_queue {
            if let Some(capacity) = state_policy::take_reserved_capacity() {
                return Ok(capacity);
            }
            if let Some(local) = self.chain_quote_permits.get(chain) {
                return queue.try_pair(chain, local, &self.permits).map_err(blocked);
            }
        }
        let chain_permit = self.chain_quote_permits.get(chain)
            .map(|permits| permits.clone().try_acquire_owned())
            .transpose()
            .map_err(|_| blocked(Scope::Chain))?;
        let global = self.permits.clone().try_acquire_owned()
            .map_err(|_| blocked(Scope::Process))?;
        Ok(Capacity { _chain: chain_permit, _global: global })
    }

    pub(super) async fn wait_for_quote_capacity(
        &self,
        chain: &str,
        deadline: Instant,
        remaining: &mut Duration,
        mut scope: Scope,
    ) -> Result<Capacity> {
        let start = Instant::now();
        if start >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let Some(queue) = &self.quote_queue else {
            return Err(scope.reject(&self.metrics));
        };
        let metrics = &self.metrics;
        let until = (start + *remaining).min(deadline);
        let chain_queue = queue.chains.get(chain);
        let full = |scope: Scope| {
            metrics.quote_queue_full.fetch_add(1, Ordering::Relaxed);
            scope.reject(metrics)
        };
        let _chain_slot = chain_queue.map(Semaphore::try_acquire)
            .transpose().map_err(|_| full(Scope::Chain))?;
        let _slot = queue.slots.try_acquire().map_err(|_| full(Scope::Process))?;
        let _timer = quote_metrics::Stage::Queue.start();
        metrics.quote_queue_waiting.fetch_add(1, Ordering::Relaxed);
        let mut waiting = Waiting { metrics, outcome: &metrics.quote_queue_cancelled };
        let acquire = async {
            if let Some(local) = self.chain_quote_permits.get(chain) {
                queue.wait_pair(chain, local, &self.permits, &mut scope).await
            } else {
                scope = Scope::Process;
                self.permits.clone().acquire_owned().await
                    .map(|global| Capacity { _chain: None, _global: global })
            }
        };
        let result = tokio::time::timeout_at(until.into(), acquire).await;
        let now = Instant::now();
        *remaining = remaining.saturating_sub(now.duration_since(start));
        // Tokio polls a ready future even after the timeout has expired.
        if let Ok(Ok(capacity)) = result {
            if now < until {
                waiting.outcome = &metrics.quote_queue_admitted;
                return Ok(capacity);
            }
        }
        waiting.outcome = &metrics.quote_queue_timeout;
        if until == deadline {
            Err(err("BUDGET_EXHAUSTED"))
        } else {
            Err(scope.reject(metrics))
        }
    }
}
