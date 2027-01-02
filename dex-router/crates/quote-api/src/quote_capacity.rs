//! Quote computation has a nonblocking admission path inside flight locks.
//! Only the outer view loop may wait, after dropping the failed attempt.
use super::*;
mod dispatch;
mod group;
pub(super) use group::{Release, Reservation};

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
    slots: Arc<Semaphore>,
    chains: BTreeMap<String, Arc<Semaphore>>,
    dispatch: Mutex<dispatch::Dispatch>,
    groups: Mutex<group::Groups>,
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
                chains.insert(chain.key.clone(), Arc::new(Semaphore::new(limit)));
            }
        }
        Some(Arc::new(Self {
            slots: Arc::new(Semaphore::new(capacity)),
            chains,
            dispatch: Mutex::default(),
            groups: Mutex::default(),
        }))
    }
}

// A view retry or an unsuccessful flight can require waiting again.
// Charge only the final queue outcome when the request exits.
#[derive(Default)]
pub(super) struct QueueOutcome<'a>(Option<&'a AtomicU64>);

impl Drop for QueueOutcome<'_> {
    fn drop(&mut self) {
        if let Some(counter) = self.0 {
            counter.fetch_add(1, Ordering::Relaxed);
        }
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
        self.acquire_quote_capacity_deferred(chain, &mut None)
    }

    pub(super) fn acquire_quote_capacity_deferred(
        &self, chain: &str, release: &mut Option<Release>,
    ) -> Result<Capacity> {
        let blocked = |scope: Scope| {
            if self.quote_queue.is_some() && state_policy::mark_capacity_blocked(scope) {
                err("RATE_LIMITED")
            } else {
                scope.reject(&self.metrics)
            }
        };
        if let Some(queue) = &self.quote_queue {
            if let Some(reserved) = state_policy::take_reserved_capacity() {
                *release = Some(reserved.release);
                return Ok(reserved.capacity);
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

    pub(super) async fn wait_for_quote_capacity<'a>(
        &'a self,
        chain: &str,
        deadline: Instant,
        remaining: &mut Duration,
        scope: Scope,
        key: Option<String>,
        outcome: &mut QueueOutcome<'a>,
    ) -> Result<Option<Reservation>> {
        let start = Instant::now();
        if start >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let Some(queue) = &self.quote_queue else {
            return Err(scope.reject(&self.metrics));
        };
        let metrics = &self.metrics;
        let until = (start + *remaining).min(deadline);
        let (group, first) = queue.join(self, chain, key, scope).map_err(|scope| {
            outcome.0 = Some(&metrics.quote_queue_full);
            scope.reject(metrics)
        })?;
        let _timer = quote_metrics::Stage::Queue.start();
        outcome.0 = Some(&metrics.quote_queue_cancelled);
        let result = group.wait(first, until).await;
        *remaining = remaining.saturating_sub(start.elapsed());
        match result {
            Ok(reserved) => {
                outcome.0 = Some(if reserved.is_some() {
                    &metrics.quote_queue_admitted
                } else {
                    &metrics.quote_queue_joined
                });
                Ok(reserved)
            }
            Err(scope) => {
                outcome.0 = Some(&metrics.quote_queue_timeout);
                if until == deadline {
                    Err(err("BUDGET_EXHAUSTED"))
                } else {
                    Err(scope.reject(metrics))
                }
            }
        }
    }
}
