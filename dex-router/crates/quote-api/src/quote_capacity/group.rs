//! A single dispatch ticket (or semaphore acquisition) survives changes of
//! representative. Closing the FIFO gate wakes every follower at once.
use super::*;
use std::future::{poll_fn, ready, Future};
use std::pin::Pin;
use std::sync::Weak;

type Key = (String, String);
pub(super) type Groups = BTreeMap<Key, Weak<Group>>;

struct Slots {
    _chain: Option<OwnedSemaphorePermit>,
    _global: OwnedSemaphorePermit,
    metrics: Arc<Metrics>,
}

impl Drop for Slots {
    fn drop(&mut self) {
        self.metrics.quote_queue_waiting.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct Group {
    queue: Arc<Queue>,
    key: Option<Key>,
    slots: Mutex<Option<Slots>>,
    turn: Arc<Semaphore>,
    chain_blocked: Arc<AtomicBool>,
    acquire: Mutex<Pin<Box<dyn Future<Output = Capacity> + Send>>>,
}

pub(crate) struct Reservation {
    pub(crate) capacity: Capacity,
    pub(crate) release: Release,
}

// Keep this guard through registration and unlock before broadcasting.
// Never transfer it to the worker.
pub(crate) struct Release(Arc<Group>);

impl Drop for Release {
    fn drop(&mut self) {
        self.0.finish();
    }
}

impl Queue {
    pub(super) fn join(
        self: &Arc<Self>, api: &Api, chain: &str, key: Option<String>, scope: Scope,
    ) -> std::result::Result<(Arc<Group>, Option<OwnedSemaphorePermit>), Scope> {
        let key = key.map(|digest| (chain.to_owned(), digest));
        let mut groups = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(group) = key.as_ref().and_then(|k| groups.get(k)).and_then(Weak::upgrade) {
            // Group's final drop needs the table lock.
            drop(groups);
            return Ok((group, None));
        }
        let local = self.chains.get(chain).cloned().map(Semaphore::try_acquire_owned)
            .transpose().map_err(|_| Scope::Chain)?;
        let global = self.slots.clone().try_acquire_owned().map_err(|_| Scope::Process)?;
        api.metrics.quote_queue_waiting.fetch_add(1, Ordering::Relaxed);
        let slots = Slots { _chain: local, _global: global, metrics: api.metrics.clone() };
        let queue = self.clone();
        let chain_blocked = Arc::new(AtomicBool::new(matches!(scope, Scope::Chain)));
        let blocked = chain_blocked.clone();
        let local = api.chain_quote_permits.get(chain).cloned();
        let global = api.permits.clone();
        let chain = chain.to_owned();
        let acquire = async move {
            if let Some(local) = local {
                queue.wait_pair(&chain, &local, &global, &blocked).await
                    .expect("private quote semaphores are never closed")
            } else {
                let permit = global.acquire_owned().await
                    .expect("private quote semaphores are never closed");
                Capacity { _chain: None, _global: permit }
            }
        };
        let turn = Arc::new(Semaphore::new(1));
        let first = turn.clone().try_acquire_owned().expect("new quote group");
        let group = Arc::new(Group {
            queue: self.clone(),
            key: key.clone(),
            slots: Mutex::new(Some(slots)),
            turn,
            chain_blocked,
            acquire: Mutex::new(Box::pin(acquire)),
        });
        if let Some(key) = key {
            groups.insert(key, Arc::downgrade(&group));
        }
        drop(groups);
        Ok((group, Some(first)))
    }
}

impl Group {
    pub(super) async fn wait(
        self: Arc<Self>, first: Option<OwnedSemaphorePermit>, until: Instant,
    ) -> std::result::Result<Option<Reservation>, Scope> {
        let wait = async {
            let turn = match first {
                Some(turn) => turn,
                None => self.turn.clone().acquire_owned().await.ok()?,
            };
            // Poll immediately on handoff to replace the old waker, even
            // when a previous dispatch has already assigned this ticket.
            let capacity = poll_fn(|cx| {
                self.acquire.lock().unwrap_or_else(|e| e.into_inner()).as_mut().poll(cx)
            }).await;
            Some((turn, capacity))
        };
        match tokio::time::timeout_at(until.into(), wait).await {
            Ok(Some((turn, capacity))) => {
                if Instant::now() < until {
                    turn.forget();
                    return Ok(Some(Reservation { capacity, release: Release(self) }));
                }
                // A timeout can still poll a ready future. Keep its grant
                // for the next representative before relinquishing the turn.
                *self.acquire.lock().unwrap_or_else(|e| e.into_inner()) = Box::pin(ready(capacity));
                drop(turn);
            }
            Ok(None) if Instant::now() < until => return Ok(None),
            _ => {}
        }
        Err(if self.chain_blocked.load(Ordering::Relaxed) { Scope::Chain } else { Scope::Process })
    }

    fn finish(&self) {
        let mut groups = self.queue.groups.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(key) = &self.key {
            if groups.get(key).is_some_and(|g| std::ptr::eq(g.as_ptr(), self)) {
                groups.remove(key);
            }
        }
        // Return the queue slots before a new group can test availability.
        self.slots.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(groups);
        self.turn.close();
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if !self.turn.is_closed() {
            self.finish();
        }
    }
}
