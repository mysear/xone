//! Best-effort refreshes borrow spare quote slots and share normal flights.
use super::*;
use tokio::sync::mpsc;

fn lead(timeout: u64, ttl: u64) -> u64 {
    let reusable = ttl.saturating_sub(quote_flight::reuse_cutoff(0, timeout, ttl));
    (timeout / 2).min(reusable / 4)
}

pub(super) fn eligible(
    verification: &str, state_policy: bool, cost_backend: bool, solana_costs: bool,
    retained: bool, truncated: bool,
) -> bool {
    verification == "FAST" && !state_policy && !cost_backend && !solana_costs
        && !retained && !truncated
}

#[derive(Default)]
pub(super) struct State {
    hits: AtomicU64,
    attempted: AtomicBool,
    lead: u64,
}

impl State {
    pub(super) fn new(config: &ConfigSnapshot) -> Arc<Self> {
        Arc::new(Self {
            lead: lead(config.config.api.quote_timeout_ms, config.config.routing.quote_ttl_ms),
            ..Self::default()
        })
    }

    pub(super) fn hit(self: &Arc<Self>, expires: u64, cutoff: u64) -> Option<Arc<Self>> {
        (self.hits.fetch_add(1, Ordering::Relaxed) != 0
            && expires.saturating_sub(cutoff) <= self.lead
            && !self.attempted.load(Ordering::Relaxed))
            .then(|| self.clone())
    }
}

pub(super) struct Refresh {
    pub(super) tx: mpsc::Sender<Job>,
    pub(super) slots: Arc<Semaphore>,
}

pub(super) enum Request {
    ExactIn(QuoteRequest),
    ExactOut(ExactOutRequest),
}

pub(super) struct Job {
    input: Request,
    view: Arc<QuoteView>,
    deadline: Instant,
    permit: Arc<quote_flight::Permit>,
    metrics: Arc<Metrics>,
    published: bool,
}

impl Drop for Job {
    fn drop(&mut self) {
        let counter = if self.published {
            &self.metrics.refresh_published
        } else {
            &self.metrics.refresh_failed
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

impl Job {
    async fn run(mut self, api: Arc<Api>) {
        if Instant::now() >= self.deadline {
            return;
        }
        let scope = scope_recovery::Quality::default();
        let permit = Some(self.permit.clone());
        let view = self.view.clone();
        let quote = async {
            match &self.input {
                Request::ExactIn(request) => api.quote_exact_in_at(
                    request, view, None, self.deadline, scope, permit,
                ).await,
                Request::ExactOut(request) => api.quote_exact_out_at(
                    request, view, None, self.deadline, scope, permit,
                ).await,
            }
        };
        self.published = matches!(
            tokio::time::timeout_at(self.deadline.into(), quote).await, Ok(Ok(_))
        );
    }
}

#[cfg(test)]
pub(super) type PublishHook = Arc<dyn Fn() -> std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<()>> + Send>,
> + Send + Sync>;

impl Api {
    pub(super) fn start_quote_refresh(&mut self, tasks: &mut cache_gc::BackgroundTasks) {
        let limit = self.config.config.api.quote_refresh_concurrency;
        if limit == 0 {
            return;
        }
        // Keep the sender out of the worker's API clone.
        let api = Arc::new(self.clone());
        let (tx, mut rx) = mpsc::channel::<Job>(limit);
        self.quote_refresh = Some(Arc::new(Refresh { tx, slots: Arc::new(Semaphore::new(limit)) }));
        tasks.0.push(tokio::spawn(async move {
            let mut jobs = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    Some(_) = jobs.join_next(), if !jobs.is_empty() => {}
                    job = rx.recv() => match job {
                        Some(job) => { jobs.spawn(job.run(api.clone())); }
                        None => break,
                    }
                }
            }
        }));
    }

    pub(super) fn reserve_refresh(
        &self, chain: &str, state: &State,
    ) -> Option<(mpsc::Permit<'_, Job>, OwnedSemaphorePermit, quote_capacity::Capacity)> {
        let refresh = self.quote_refresh.as_ref()?;
        let tx = refresh.tx.try_reserve().ok()?;
        let slot = refresh.slots.clone().try_acquire_owned().ok()?;
        let capacity = self.try_refresh_capacity(chain)?;
        if state.attempted.swap(true, Ordering::Relaxed) {
            return None;
        }
        Some((tx, slot, capacity))
    }

    pub(super) fn send_refresh(
        &self, tx: mpsc::Permit<'_, Job>, permit: Arc<quote_flight::Permit>,
        (input, view): (Request, Arc<QuoteView>),
    ) {
        self.metrics.refresh_started.fetch_add(1, Ordering::Relaxed);
        tx.send(Job {
            input, view, permit, metrics: self.metrics.clone(), published: false,
            deadline: Instant::now() + Duration::from_millis(self.config.config.api.quote_timeout_ms),
        });
    }

    pub(super) fn check_quote_view(&self, view: &Arc<QuoteView>, refreshing: bool) -> Result<()> {
        let (current, _) = self.checked_current_view(view)?;
        if refreshing && !Arc::ptr_eq(&current, view) {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lead_is_bounded_by_both_budgets() {
        assert_eq!(lead(1500, 5000), 750);
        assert_eq!(lead(1500, 101), 12);
        assert_eq!(lead(1500, 1), 0);
        assert_eq!(lead(1, u64::MAX), 0);
        assert_eq!(lead(u64::MAX, 0), 0);
        assert_eq!(lead(u64::MAX, u64::MAX), 1 << 61);
    }

    #[test]
    fn hit_requires_prior_reuse_and_includes_the_lead_boundary() {
        let fresh = || Arc::new(State { lead: 750, ..State::default() });
        assert!(fresh().hit(5000, 4251).is_none());

        let state = fresh();
        assert!(state.hit(5000, 4000).is_none());
        assert!(state.hit(5000, 4249).is_none());
        assert!(state.hit(5000, 4250).is_some());
        state.attempted.store(true, Ordering::Relaxed);
        assert!(state.hit(5000, 4251).is_none());
    }

    #[test]
    fn only_fast_without_extra_work_is_eligible() {
        assert!(eligible("FAST", false, false, false, false, false));
        assert!(!eligible("VERIFIED", false, false, false, false, false));
        for i in 0..5 {
            assert!(!eligible("FAST", i == 0, i == 1, i == 2, i == 3, i == 4));
        }
    }
}
