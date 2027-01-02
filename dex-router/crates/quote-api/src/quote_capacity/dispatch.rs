//! A chain permit may be handed off before its waiter gets CPU time.
//! In the two-level case, let any caller advance those handoffs before
//! assigning the next global permit, in original ticket order.
use super::*;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use tokio::sync::AcquireError;

type Slot = std::result::Result<OwnedSemaphorePermit, AcquireError>;

struct Entry {
    wake: Waker,
    chain: Option<OwnedSemaphorePermit>,
}

#[derive(Default)]
struct Line {
    waiters: BTreeMap<u64, Entry>,
    acquisition: Option<Pin<Box<dyn Future<Output = Slot> + Send>>>,
}

impl Line {
    // One semaphore registration per line. A change of head (including
    // cancellation) updates the waker without surrendering the line's turn.
    fn take(&mut self, slots: &Arc<Semaphore>) -> Option<OwnedSemaphorePermit> {
        let (_, head) = self.waiters.first_key_value()?;
        if self.acquisition.is_none() {
            if let Ok(permit) = slots.clone().try_acquire_owned() {
                return Some(permit);
            }
        }
        // A cooperative yield here would look like an unavailable chain
        // to a newer caller. Only poll one semaphore operation at a time.
        let future = self.acquisition.get_or_insert_with(|| {
            Box::pin(tokio::task::unconstrained(slots.clone().acquire_owned()))
        });
        let Poll::Ready(result) = future.as_mut().poll(&mut Context::from_waker(&head.wake)) else {
            return None;
        };
        self.acquisition = None;
        Some(result.expect("private quote semaphores are never closed"))
    }
}

#[derive(Default)]
pub(super) struct Dispatch {
    next: u64,
    chains: BTreeMap<String, (Arc<Semaphore>, Line)>,
    process: Line,
    assigned: BTreeMap<u64, Capacity>,
}

impl Dispatch {
    fn promote(&mut self) -> u64 {
        let mut earliest_blocked = u64::MAX;
        // Visit only blocked chains, never the tail of a blocked line.
        self.chains.retain(|_, (slots, line)| {
            while let Some(permit) = line.take(slots) {
                let (id, mut entry) = line.waiters.pop_first().unwrap();
                entry.chain = Some(permit);
                self.process.waiters.insert(id, entry);
            }
            let Some((&id, _)) = line.waiters.first_key_value() else { return false };
            earliest_blocked = earliest_blocked.min(id);
            true
        });
        earliest_blocked
    }

    fn advance(
        &mut self,
        global: &Arc<Semaphore>,
        spare: &mut Option<OwnedSemaphorePermit>,
        wakes: &mut Vec<Waker>,
        current: Option<u64>,
    ) {
        let mut earliest_blocked = self.promote();
        while let Some((&first, _)) = self.process.waiters.first_key_value() {
            let permit = if let Some(slot) = spare.take_if(|_| self.process.acquisition.is_none()) {
                slot
            } else {
                let Some(permit) = self.process.take(global) else { break };
                // A concurrent return may have opened an older ticket's
                // chain after our first scan but before this global grant.
                if earliest_blocked < first {
                    earliest_blocked = self.promote();
                }
                permit
            };
            let (id, entry) = self.process.waiters.pop_first().unwrap();
            self.assigned.insert(id, Capacity {
                _chain: entry.chain,
                _global: permit,
            });
            if current != Some(id) {
                wakes.push(entry.wake);
            }
        }
        if self.process.waiters.is_empty() {
            self.process.acquisition = None;
        }
    }
}

struct Ticket<'a> {
    queue: &'a Queue,
    chain: &'a str,
    global: &'a Arc<Semaphore>,
    id: Option<u64>,
}

impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        self.queue.update(|state, wakes| {
            if let Some((_, line)) = state.chains.get_mut(self.chain) {
                line.waiters.remove(&id);
            }
            state.process.waiters.remove(&id);
            state.assigned.remove(&id);
            state.advance(self.global, &mut None, wakes, None);
        });
    }
}

impl Queue {
    fn update<T>(&self, f: impl FnOnce(&mut Dispatch, &mut Vec<Waker>) -> T) -> T {
        let mut wakes = Vec::new();
        let result = f(&mut self.dispatch.lock().unwrap_or_else(|e| e.into_inner()), &mut wakes);
        for wake in wakes {
            wake.wake();
        }
        result
    }

    pub(super) fn try_pair(
        &self, chain: &str, local: &Arc<Semaphore>, global: &Arc<Semaphore>,
    ) -> std::result::Result<Capacity, Scope> {
        self.update(|state, wakes| {
            if state.chains.contains_key(chain) {
                state.advance(global, &mut None, wakes, None);
                if state.chains.contains_key(chain) {
                    return Err(Scope::Chain);
                }
            }
            let permit = local.clone().try_acquire_owned().map_err(|_| Scope::Chain)?;
            loop {
                let mut spare = Some(global.clone().try_acquire_owned().map_err(|_| Scope::Process)?);
                // Check every newly acquired slot, including one left over
                // after handing our first to an older ticket.
                if !state.chains.is_empty() || !state.process.waiters.is_empty() {
                    state.advance(global, &mut spare, wakes, None);
                }
                if let Some(slot) = spare {
                    return Ok(Capacity { _chain: Some(permit), _global: slot });
                }
            }
        })
    }

    pub(super) async fn wait_pair(
        &self, chain: &str, local: &Arc<Semaphore>, global: &Arc<Semaphore>, chain_blocked: &AtomicBool,
    ) -> std::result::Result<Capacity, AcquireError> {
        let mut ticket = Ticket { queue: self, chain, global, id: None };
        poll_fn(|cx| self.update(|state, wakes| {
            let id = *ticket.id.get_or_insert_with(|| {
                state.next += 1;
                let (_, line) = state.chains.entry(chain.to_owned())
                    .or_insert_with(|| (local.clone(), Line::default()));
                line.waiters.insert(state.next, Entry { wake: cx.waker().clone(), chain: None });
                state.next
            });
            if let Some(entry) = state.process.waiters.get_mut(&id) {
                entry.wake.clone_from(cx.waker());
            } else if let Some((_, line)) = state.chains.get_mut(chain) {
                if let Some(entry) = line.waiters.get_mut(&id) {
                    entry.wake.clone_from(cx.waker());
                }
            }
            state.advance(global, &mut None, wakes, Some(id));
            chain_blocked.store(
                state.chains.get(chain).is_some_and(|(_, line)| line.waiters.contains_key(&id)),
                Ordering::Relaxed,
            );
            if let Some(capacity) = state.assigned.remove(&id) {
                ticket.id = None;
                return Poll::Ready(Ok(capacity));
            }
            Poll::Pending
        })).await
    }
}

#[cfg(test)]
impl Queue {
    pub(crate) fn assert_idle(&self, capacity: usize) {
        assert_eq!(self.slots.available_permits(), capacity);
        for slots in self.chains.values() {
            assert_eq!(slots.available_permits(), (capacity - (capacity / 4).max(1)).max(1));
        }
        assert!(self.groups.lock().unwrap().is_empty());
        let state = self.dispatch.lock().unwrap();
        assert!(state.chains.is_empty());
        assert!(state.process.waiters.is_empty());
        assert!(state.process.acquisition.is_none());
        assert!(state.assigned.is_empty());
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn check_cancelled_head_handoff(blocked: Scope) {
        let queue = Queue {
            slots: Arc::new(Semaphore::new(2)),
            chains: BTreeMap::new(),
            dispatch: Mutex::default(),
            groups: Mutex::default(),
        };
        let limit = match blocked {
            Scope::Chain => 1,
            Scope::Process => 2,
        };
        let local = Arc::new(Semaphore::new(limit));
        let global = Arc::new(Semaphore::new(1));
        // For global contention both waiters must be able to take a chain slot.
        let held = Capacity {
            _chain: matches!(blocked, Scope::Chain).then(|| local.clone().try_acquire_owned().unwrap()),
            _global: global.clone().try_acquire_owned().unwrap(),
        };
        let first = Arc::<WakeCount>::default();
        let second = Arc::<WakeCount>::default();
        let w1 = Waker::from(first.clone());
        let w2 = Waker::from(second.clone());
        let scope1 = AtomicBool::new(false);
        let scope2 = AtomicBool::new(false);
        let mut t1 = Box::pin(queue.wait_pair("a", &local, &global, &scope1));
        let mut t2 = Box::pin(queue.wait_pair("a", &local, &global, &scope2));
        assert!(t1.as_mut().poll(&mut Context::from_waker(&w1)).is_pending());
        assert!(t2.as_mut().poll(&mut Context::from_waker(&w2)).is_pending());
        {
            let state = queue.dispatch.lock().unwrap();
            match blocked {
                Scope::Chain => assert_eq!(state.chains["a"].1.waiters.len(), 2),
                Scope::Process => assert_eq!(state.process.waiters.len(), 2),
            }
        }
        assert_eq!(first.0.load(Ordering::Relaxed), 0);
        drop(held);
        assert_eq!(first.0.load(Ordering::Relaxed), 1);
        assert_eq!(second.0.load(Ordering::Relaxed), 0);

        // Polling either waiter could advance the queue and mask a lost wake.
        drop(t1);
        assert_eq!(second.0.load(Ordering::Relaxed), 1, "cancellation did not wake T2");
        let Poll::Ready(Ok(pair)) = t2.as_mut().poll(&mut Context::from_waker(&w2)) else {
            panic!("T2 did not receive both permits on its first poll after cancellation");
        };
        drop(pair);
        assert_eq!(local.available_permits(), limit);
        assert_eq!(global.available_permits(), 1);
        let state = queue.dispatch.lock().unwrap();
        assert!(state.chains.is_empty());
        assert!(state.process.waiters.is_empty());
        assert!(state.process.acquisition.is_none());
        assert!(state.assigned.is_empty());
    }

    #[test]
    fn cancelling_woken_chain_head_wakes_next_waiter() {
        check_cancelled_head_handoff(Scope::Chain);
    }

    #[test]
    fn cancelling_woken_global_head_wakes_next_waiter() {
        check_cancelled_head_handoff(Scope::Process);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn seeded_three_chain_contention_and_cancellation() {
        use tokio::sync::Barrier;
        use tokio::task::JoinSet;
        use tokio::time::{sleep, timeout};

        const TASKS: usize = 400;
        const GLOBAL: usize = 4;
        const LOCAL: usize = 3;
        let mut seed = 0x7f4a_7c15_9e37_79b9u64;
        // Generate the workload before spawning each task so scheduling
        // cannot change the chain mix, cancellation deadlines or work times.
        let mut draw = |upper: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % upper
        };
        for round in 0..12 {
            let queue = Arc::new(Queue {
                slots: Arc::new(Semaphore::new(TASKS)),
                chains: BTreeMap::new(),
                dispatch: Mutex::default(),
                groups: Mutex::default(),
            });
            let global = Arc::new(Semaphore::new(GLOBAL));
            let active = Arc::new(AtomicUsize::new(0));
            let chains = ["a", "b", "c"].map(|name| {
                (name, Arc::new(Semaphore::new(LOCAL)), Arc::new(AtomicUsize::new(0)))
            });
            let start = Arc::new(Barrier::new(TASKS));
            let mut tasks = JoinSet::new();
            for _ in 0..TASKS {
                let (name, local, running) = chains[match draw(16) {
                    0 => 1,
                    1 => 2,
                    _ => 0,
                }].clone();
                let cancel = draw(4) == 0;
                let limit = Duration::from_millis(1 + draw(90));
                let work = Duration::from_millis(1 + draw(3));
                let (queue, start) = (queue.clone(), start.clone());
                let (global, active) = (global.clone(), active.clone());
                tasks.spawn(async move {
                    start.wait().await;
                    let pair = match queue.try_pair(name, &local, &global) {
                        Ok(pair) => pair,
                        Err(scope) => {
                            let blocked = AtomicBool::new(matches!(scope, Scope::Chain));
                            let wait = queue.wait_pair(name, &local, &global, &blocked);
                            tokio::select! {
                                biased;
                                _ = sleep(limit), if cancel => return false,
                                pair = wait => pair.unwrap(),
                            }
                        }
                    };
                    assert!(Arc::ptr_eq(pair._global.semaphore(), &global));
                    assert!(Arc::ptr_eq(pair._chain.as_ref().unwrap().semaphore(), &local));
                    assert!(active.fetch_add(1, Ordering::SeqCst) < GLOBAL);
                    assert!(running.fetch_add(1, Ordering::SeqCst) < LOCAL);
                    sleep(work).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    active.fetch_sub(1, Ordering::SeqCst);
                    drop(pair);
                    true
                });
            }
            let successes = timeout(Duration::from_secs(5), async {
                let mut successes = 0;
                while let Some(result) = tasks.join_next().await {
                    successes += usize::from(result.unwrap());
                }
                successes
            }).await.unwrap_or_else(|_| panic!("dispatch stalled in round {round}"));
            let cancelled = TASKS - successes;
            assert!(
                successes >= 240 && cancelled >= 40,
                "round {round}: {successes} admitted, {cancelled} cancelled"
            );
            assert_eq!(active.load(Ordering::SeqCst), 0);
            assert_eq!(global.available_permits(), GLOBAL);
            for (name, local, running) in chains {
                assert_eq!(running.load(Ordering::SeqCst), 0);
                assert_eq!(local.available_permits(), LOCAL, "round {round}, chain {name}");
            }
            let state = queue.dispatch.lock().unwrap();
            assert!(state.chains.is_empty());
            assert!(state.process.waiters.is_empty());
            assert!(state.process.acquisition.is_none());
            assert!(state.assigned.is_empty());
        }
    }

    #[tokio::test]
    async fn chain_release_during_global_poll_preserves_ticket_order() {
        let local = Arc::new(Semaphore::new(1));
        let global = Arc::new(Semaphore::new(1));
        let held = Capacity {
            _chain: Some(local.clone().try_acquire_owned().unwrap()),
            _global: global.clone().try_acquire_owned().unwrap(),
        };
        let mut state = Dispatch::default();
        let mut blocked = Line::default();
        let wake = Waker::noop().clone();
        blocked.waiters.insert(1, Entry { wake: wake.clone(), chain: None });
        state.chains.insert("a".into(), (local, blocked));
        state.process.waiters.insert(2, Entry {
            wake,
            chain: Some(Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap()),
        });
        // Release A after the initial scan saw its chain full, exactly
        // when the later B ticket's global acquisition becomes ready.
        let process = global.clone();
        state.process.acquisition = Some(Box::pin(async move {
            drop(held);
            process.acquire_owned().await
        }));
        state.advance(&global, &mut None, &mut Vec::new(), None);
        assert!(state.assigned.contains_key(&1));
        assert!(state.process.waiters.contains_key(&2));
    }
}
