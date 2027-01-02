//! Share only active addressless computations. Each subscriber still owns its
//! view checks, request deadline and traversal accounting across refreshes.
use super::*;
use std::sync::Weak;
use tokio::sync::watch;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Key {
    view: usize,
    config: usize,
    request: String,
    previous: u64,
}

impl Key {
    pub(super) fn new(
        request: &Estimate,
        view: &Arc<QuoteView>,
        config: &Arc<ConfigSnapshot>,
        traversal: Option<&AtomicU64>,
    ) -> Result<Self> {
        // Every subscriber pins these exact allocations. Republishing even
        // the same height must not revive a revoked computation.
        Ok(Self {
            view: Arc::as_ptr(view) as usize,
            config: Arc::as_ptr(config) as usize,
            request: {
                let digest = hash(&(&view.reference.block.chain_key, request))?;
                quote_trace::bind(
                    view,
                    &digest,
                    matches!(request.amounts, Amounts::ExactOut { .. }),
                    true,
                );
                digest
            },
            previous: traversal.map_or(0, |counter| counter.load(Ordering::Relaxed)),
        })
    }
}

#[derive(Default)]
pub(crate) struct Flights(Mutex<BTreeMap<Key, Weak<Subscribers>>>);

#[derive(Clone)]
struct Outcome {
    response: Result<Value>,
    consumed: u64,
}

pub(super) struct Subscribers {
    result: watch::Receiver<Option<Arc<Outcome>>>,
    _cancel: CancelOnDrop,
}

// Owned by the blocking job. Retire before releasing the compute permit,
// including on panic. A cancelled group can already have been replaced.
struct Registration<P> {
    flights: Arc<Flights>,
    key: Key,
    group: Weak<Subscribers>,
    _permit: P,
}

impl<P> Drop for Registration<P> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.flights.0.lock() {
            if active.get(&self.key).is_some_and(|g| g.ptr_eq(&self.group)) {
                active.remove(&self.key);
            }
        }
    }
}

impl Flights {
    #[cfg(test)]
    pub(crate) fn is_unlocked(&self) -> bool {
        self.0.try_lock().is_ok()
    }

    pub(super) fn subscribe<P: Send + 'static>(
        self: &Arc<Self>,
        key: Key,
        metrics: &Metrics,
        acquire: impl FnOnce(&mut Option<quote_capacity::Release>) -> Result<P>,
        calculate: impl FnOnce(&AtomicBool, &AtomicU64) -> Result<Value> + Send + 'static,
    ) -> Result<Arc<Subscribers>> {
        let mut release = None;
        let mut active = self.0.lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
        if let Some(group) = active.get(&key).and_then(Weak::upgrade) {
            metrics.estimate_joined.fetch_add(1, Ordering::Relaxed);
            return Ok(group);
        }
        // Nonblocking admission bounds both worker count and map size.
        let permit = acquire(&mut release)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let (sender, result) = watch::channel(None);
        let group = Arc::new(Subscribers {
            result,
            _cancel: CancelOnDrop(cancelled.clone()),
        });
        let consumed = AtomicU64::new(key.previous);
        active.insert(key.clone(), Arc::downgrade(&group));
        let registration = Registration {
            flights: self.clone(),
            key,
            group: Arc::downgrade(&group),
            _permit: permit,
        };
        drop(active);
        // Broadcast after registration and outside the shared flight lock.
        drop(release);
        metrics.estimate_started.fetch_add(1, Ordering::Relaxed);
        quote_metrics::spawn(move || {
            let response = calculate(&cancelled, &consumed);
            drop(registration);
            sender.send_replace(Some(Arc::new(Outcome {
                response,
                consumed: consumed.into_inner(),
            })));
        });
        Ok(group)
    }
}

impl Subscribers {
    pub(super) async fn wait(
        self: Arc<Self>,
        deadline: Instant,
        traversal: Option<&AtomicU64>,
    ) -> Result<Value> {
        let mut result = self.result.clone();
        tokio::time::timeout_at(deadline.into(), result.changed())
            .await
            .map_err(|_| err("BUDGET_EXHAUSTED"))?
            .map_err(|_| err("COMPUTE_TASK_FAILED"))?;
        let outcome = result
            .borrow()
            .clone()
            .ok_or_else(|| err("COMPUTE_TASK_FAILED"))?;
        drop(result);
        drop(self);
        if let Some(counter) = traversal {
            counter.store(outcome.consumed, Ordering::Relaxed);
        }
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        Arc::unwrap_or_clone(outcome).response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn key() -> Key {
        Key {
            view: 1,
            config: 1,
            request: "estimate".into(),
            previous: 3,
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn join(flights: &Arc<Flights>, metrics: &Metrics) -> Arc<Subscribers> {
        flights
            .subscribe(
                key(),
                metrics,
                |_| -> Result<()> { panic!("duplicate acquired a permit") },
                |_, _| panic!("duplicate computation"),
            )
            .unwrap()
    }

    #[tokio::test]
    async fn estimate_flight_charges_each_subscriber_and_keeps_other_budgets_separate() {
        let flights = Arc::new(Flights::default());
        let metrics = Metrics::default();
        let (release, ready) = mpsc::channel();
        let first = flights
            .subscribe(
                key(),
                &metrics,
                |_| Ok(()),
                move |_, ticks| {
                    ready.recv().unwrap();
                    assert_eq!(ticks.fetch_add(5, Ordering::Relaxed), 3);
                    Ok(json!({"value":42}))
                },
            )
            .unwrap();
        let second = join(&flights, &metrics);
        for other in [
            Key {
                previous: 4,
                ..key()
            },
            Key { config: 2, ..key() },
            Key { view: 2, ..key() },
            Key {
                request: "different".into(),
                ..key()
            },
        ] {
            let denied = flights.subscribe(
                other,
                &metrics,
                |_| Err::<(), _>(err("RATE_LIMITED")),
                |_, _| unreachable!(),
            );
            assert_eq!(denied.err(), Some(err("RATE_LIMITED")));
        }
        assert_eq!(flights.0.lock().unwrap().len(), 1);
        release.send(()).unwrap();
        for subscriber in [first, second] {
            let counter = AtomicU64::new(3);
            let response = subscriber.wait(deadline(), Some(&counter)).await.unwrap();
            assert_eq!(response["value"], 42);
            assert_eq!(counter.into_inner(), 8);
        }
        assert_eq!(metrics.estimate_started.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.estimate_joined.load(Ordering::Relaxed), 1);
        assert!(flights.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn estimate_flight_survives_first_drop_and_short_waiter_then_retries_error() {
        let flights = Arc::new(Flights::default());
        let metrics = Metrics::default();
        let (release, ready) = mpsc::channel();
        let first = flights
            .subscribe(
                key(),
                &metrics,
                |_| Ok(()),
                move |cancelled, ticks| {
                    ready.recv().unwrap();
                    assert!(!cancelled.load(Ordering::Relaxed));
                    ticks.fetch_add(4, Ordering::Relaxed);
                    Err(err("NO_ROUTE"))
                },
            )
            .unwrap();
        let follower = join(&flights, &metrics);
        drop(first);
        let expired = join(&flights, &metrics).wait(Instant::now(), None).await;
        assert_eq!(expired, Err(err("BUDGET_EXHAUSTED")));
        release.send(()).unwrap();
        let counter = AtomicU64::new(3);
        assert_eq!(
            follower.wait(deadline(), Some(&counter)).await,
            Err(err("NO_ROUTE"))
        );
        assert_eq!(counter.into_inner(), 7);
        let retry = flights
            .subscribe(key(), &metrics, |_| Ok(()), |_, _| Ok(json!(5)))
            .unwrap();
        assert_eq!(retry.wait(deadline(), None).await.unwrap(), 5);
        assert_eq!(metrics.estimate_started.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn estimate_flight_last_drop_cancels_without_retiring_replacement() {
        let flights = Arc::new(Flights::default());
        let metrics = Metrics::default();
        let (release, ready) = mpsc::channel();
        let (retired, done) = tokio::sync::oneshot::channel::<()>();
        let (observed, cancellation) = tokio::sync::oneshot::channel();
        let first = flights
            .subscribe(
                key(),
                &metrics,
                |_| Ok(retired),
                move |cancelled, _| {
                    ready.recv().unwrap();
                    observed.send(cancelled.load(Ordering::Relaxed)).unwrap();
                    Err(err("BUDGET_EXHAUSTED"))
                },
            )
            .unwrap();
        drop(first);
        let (finish, waiting) = mpsc::channel();
        let next = flights
            .subscribe(
                key(),
                &metrics,
                |_| Ok(()),
                move |_, _| {
                    waiting.recv().unwrap();
                    Ok(json!(42))
                },
            )
            .unwrap();
        release.send(()).unwrap();
        assert!(tokio::time::timeout_at(deadline().into(), done)
            .await
            .unwrap()
            .is_err());
        assert!(cancellation.await.unwrap());
        let subscriber = join(&flights, &metrics);
        finish.send(()).unwrap();
        assert_eq!(next.wait(deadline(), None).await.unwrap(), 42);
        assert_eq!(subscriber.wait(deadline(), None).await.unwrap(), 42);
    }
}
