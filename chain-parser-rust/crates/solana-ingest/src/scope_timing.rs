//! Publication milestones are process-local. A scrape never establishes
//! readiness, contacts authority, or clones a Bank's account payload.
use super::*;
use crate::scope::BaselineKind;
use std::{fmt::Write, time::Instant};

pub(super) struct Timings {
    start: Instant,
    chains: BTreeMap<String, ChainTiming>,
}

struct ChainTiming {
    configured: BTreeSet<String>,
    max_age_ms: u64,
    stream: bool,
    injected: bool,
    state: Mutex<Milestones>,
}

#[derive(Clone, Copy)]
pub(super) enum Baseline {
    Current,
    Recent {
        timestamp_ms: u64,
        bytes: Option<u64>,
    },
}

struct BaselineMetrics {
    source: &'static str,
    age_ms: u64,
    bytes: Option<u64>,
}

#[derive(Default)]
struct Milestones {
    first: Option<Duration>,
    target: Option<Duration>,
    subscribed: Option<Duration>,
    overflows: u64,
    last: Option<SnapshotRef>,
    bank: Option<(SnapshotRef, Baseline)>,
    costs: BTreeMap<BaselineKind, (Instant, Duration)>,
    cost_source: String,
    cost_scope: String,
}

impl Timings {
    pub(super) fn new(start: Instant, config: &ConfigSnapshot, online: bool) -> Self {
        let chains = config
            .config
            .chains
            .iter()
            .map(|chain| {
                (
                    chain.key.clone(),
                    ChainTiming {
                        configured: chain.pools.iter().map(|p| p.id.clone()).collect(),
                        max_age_ms: config.config.baseline_age_ms(&chain.key),
                        stream: online && config.config.yellowstone.contains_key(&chain.key),
                        injected: !online,
                        state: Mutex::default(),
                    },
                )
            })
            .collect();
        Self { start, chains }
    }

    pub(super) fn restore_estimates(
        &self,
        reference: &SnapshotRef,
        source: &str,
    ) -> BTreeMap<BaselineKind, Duration> {
        let Some(timing) = self.chains.get(&reference.block.chain_key) else {
            return BTreeMap::new();
        };
        let mut state = timing.lock();
        if state.cost_source != source || state.cost_scope != reference.scope_hash {
            state.cost_source = source.to_owned();
            state.cost_scope = reference.scope_hash.clone();
            state.costs.clear();
        }
        state
            .costs
            .retain(|_, (time, _)| time.elapsed() < Duration::from_secs(300));
        state
            .costs
            .iter()
            .map(|(&kind, &(_, elapsed))| (kind, elapsed))
            .collect()
    }

    pub(super) fn record_restore(
        &self,
        reference: &SnapshotRef,
        kind: BaselineKind,
        cost: Duration,
    ) {
        if let Some(timing) = self.chains.get(&reference.block.chain_key) {
            let mut state = timing.lock();
            let estimate = state
                .costs
                .get(&kind)
                .map_or(cost, |(_, old)| *old / 2 + cost / 2);
            state.costs.insert(kind, (Instant::now(), estimate));
        }
    }

    pub(super) fn applied_bank(&self, reference: &SnapshotRef, baseline: Baseline) {
        if let Some(timing) = self
            .chains
            .get(&reference.block.chain_key)
            .filter(|t| t.stream)
        {
            timing.lock().bank = Some((reference.clone(), baseline));
        }
    }

    pub(super) fn subscribed(&self, key: &str) {
        if let Some(timing) = self.chains.get(key).filter(|t| t.stream) {
            timing.lock().subscribed.get_or_insert(self.start.elapsed());
        }
    }

    pub(super) fn stream_failure(&self, key: &str, code: &str) {
        // Count the underlying failure before capacity recovery can turn it
        // into a WAL rotation. Scheduled segment rotations are not overflows.
        if matches!(
            code,
            "STREAM_BUFFER_LIMIT"
                | "STREAM_COMBINED_BUFFER_LIMIT"
                | "STREAM_SLOT_LIMIT"
                | "STREAM_WAL_CAPACITY"
                | "WAL_NATIVE_CAPTURE_CAPACITY"
                | "WAL_SCOPE_TRANSITION_PARENT_LIMIT"
                | "STREAM_SCOPE_TRANSITION_PARENT_BUDGET"
                | "BANK_MANIFEST_WINDOW_LIMIT"
        ) {
            if let Some(timing) = self.chains.get(key).filter(|t| t.stream) {
                let mut state = timing.lock();
                state.overflows = state.overflows.saturating_add(1);
            }
        }
    }

    pub(super) fn status(&self, key: &str, snapshot: Option<&Snapshot>) -> Option<Value> {
        let timing = self.chains.get(key)?;
        let state = timing.lock();
        let mut report = json!({
            "configured_scope_pool_count": timing.configured.len(),
            "active_scope_pool_count": 0,
        });
        if let Some((snapshot, age)) = timing.active(&state, snapshot) {
            report["active_scope_pool_count"] = snapshot.pools.len().into();
            report["online_generation"] = snapshot.reference.online_generation.into();
            report["online_state_age_ms"] = age.into();
            if let Some(base) = timing.baseline(&state, snapshot, age) {
                report["baseline_source"] = base.source.into();
                report["baseline_age_ms"] = base.age_ms.into();
                if let Some(bytes) = base.bytes {
                    report["bounded_tail_bytes"] = bytes.into();
                }
            }
        }
        for (name, elapsed) in [
            ("first_qualified_snapshot_ms", state.first),
            ("startup_to_target_scope_ready_ms", state.target),
            ("startup_to_live_subscription_ms", state.subscribed),
        ] {
            if let Some(elapsed) = elapsed {
                report[name] = (elapsed.as_millis() as u64).into();
            }
        }
        if timing.stream {
            report["live_buffer_overflows"] = state.overflows.into();
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_scope_then_configured_ids_and_stream_counters() {
        let mut snapshot = crate::owner_baseline::snapshot(now_ms());
        let key = snapshot.reference.block.chain_key.clone();
        let timing = ChainTiming {
            configured: BTreeSet::from([snapshot.pools[0].pool_id.clone()]),
            max_age_ms: 60_000,
            stream: true,
            injected: false,
            state: Mutex::default(),
        };
        let timings = Timings {
            start: Instant::now(),
            chains: BTreeMap::from([(key.clone(), timing)]),
        };
        let timing = &timings.chains[&key];
        let mut partial = snapshot.clone();
        partial.pools[0].pool_id = "different".into();
        partial.reference.scope_hash = xone_domain::scope_hash(&partial.pools).unwrap();
        timing.observe(&partial, Duration::from_millis(1));
        timings.applied_bank(&partial.reference, Baseline::Current);
        let report = timings.status(&key, Some(&partial)).unwrap();
        assert_eq!(report["baseline_source"], "CURRENT_CHAIN_STATE");
        assert_eq!(report["bounded_tail_bytes"], 0);
        assert_eq!(report["baseline_age_ms"], report["online_state_age_ms"]);
        assert_eq!(report["first_qualified_snapshot_ms"], 1);
        assert!(report.get("startup_to_target_scope_ready_ms").is_none());
        assert!(report.get("startup_to_live_subscription_ms").is_none());
        assert_eq!(
            timings.status(&key, Some(&snapshot)).unwrap()["active_scope_pool_count"],
            0
        );
        timings.subscribed(&key);
        timings.stream_failure(&key, "STREAM_WAL_SEGMENT_ROTATED");
        timings.stream_failure(&key, "STREAM_BUFFER_LIMIT");
        timings.stream_failure(&key, "WAL_SCOPE_TRANSITION_PARENT_LIMIT");
        timing.observe(&snapshot, Duration::from_millis(2));
        // Never attach the previous scope's baseline at the same slot.
        assert!(timings
            .status(&key, Some(&snapshot))
            .unwrap()
            .get("baseline_source")
            .is_none());
        let timestamp_ms = snapshot.reference.block.timestamp_ms - 5000;
        timings.applied_bank(
            &snapshot.reference,
            Baseline::Recent {
                timestamp_ms,
                bytes: Some(1729),
            },
        );
        timing.observe(&snapshot, Duration::from_millis(3));
        let report = timings.status(&key, Some(&snapshot)).unwrap();
        assert_eq!(report["baseline_source"], "RECENT_VERIFIED_SNAPSHOT");
        assert_eq!(report["bounded_tail_bytes"], 1729);
        assert!(report["baseline_age_ms"].as_u64().unwrap() >= 5000);
        timings.applied_bank(
            &snapshot.reference,
            Baseline::Recent {
                timestamp_ms,
                bytes: None,
            },
        );
        assert!(timings
            .status(&key, Some(&snapshot))
            .unwrap()
            .get("bounded_tail_bytes")
            .is_none());
        assert_eq!(report["startup_to_target_scope_ready_ms"], 2);
        assert_eq!(report["first_qualified_snapshot_ms"], 1);
        assert_eq!(report["live_buffer_overflows"], 2);
        assert!(report["startup_to_live_subscription_ms"].is_number());
        snapshot.reference.block.timestamp_ms -= 120_000;
        timing.observe(&snapshot, Duration::from_millis(4));
        assert!(timings
            .status(&key, Some(&snapshot))
            .unwrap()
            .get("online_state_age_ms")
            .is_none());
    }

    #[tokio::test]
    async fn publication_precedes_scrape_and_suspension_removes_live_metrics() {
        let parser = super::super::scope_tests::fixture("publication-metrics").await;
        let key = &parser.config.config.chains[0].key;
        // The fixture installs its catalog only after startup. This is not
        // a static recovery target, and this source is not Yellowstone.
        let report = parser.scope_timing.status(key, None).unwrap();
        assert!(report["first_qualified_snapshot_ms"].is_number());
        assert_eq!(report["configured_scope_pool_count"], 0);
        let mut output = String::new();
        parser.append_scope_metrics(&mut output);
        assert!(output.contains(&format!(
            "xone_baseline_source_info{{chain={key:?},source=\"INJECTED_SNAPSHOT\"}} 1\n"
        )));
        assert!(output.contains(&format!(
            "xone_active_scope_pool_count{{chain={key:?}}} 1\n"
        )));
        assert!(!output.contains("xone_startup_to_target_scope_ready_seconds"));
        assert!(!output.contains("xone_startup_to_live_subscription_seconds"));
        assert!(!output.contains("xone_live_buffer_overflow_total"));
        parser.stores[key].lock().unwrap().suspend();
        output.clear();
        parser.append_scope_metrics(&mut output);
        assert!(output.contains(&format!(
            "xone_active_scope_pool_count{{chain={key:?}}} 0\n"
        )));
        assert!(output.contains("xone_first_qualified_snapshot_seconds"));
        assert!(!output.contains("xone_online_state_age_seconds"));
        assert!(!output.contains("xone_online_generation"));
        assert!(!output.contains("xone_baseline_source_info"));
        assert!(!output.contains("xone_baseline_age_seconds"));
        assert!(!output.contains("xone_bounded_tail_bytes"));
        let path = parser.config.resolve(&parser.config.config.state.path);
        parser.close().await;
        drop(parser);
        std::fs::remove_dir_all(path).unwrap();
    }
}

impl ChainTiming {
    fn baseline(
        &self,
        state: &Milestones,
        snapshot: &Snapshot,
        age_ms: u64,
    ) -> Option<BaselineMetrics> {
        // Reconciliation alone never publishes. Online RPC always reconstructs a
        // whole anchor; only the certified Bank adapter can align a previous one.
        let baseline = if self.stream {
            let (reference, base) = state.bank.as_ref()?;
            if reference != &snapshot.reference {
                return None;
            }
            *base
        } else {
            Baseline::Current
        };
        Some(match baseline {
            Baseline::Current => BaselineMetrics {
                source: if self.injected {
                    "INJECTED_SNAPSHOT"
                } else {
                    "CURRENT_CHAIN_STATE"
                },
                age_ms,
                bytes: Some(0),
            },
            Baseline::Recent {
                timestamp_ms,
                bytes,
            } => BaselineMetrics {
                source: "RECENT_VERIFIED_SNAPSHOT",
                age_ms: now_ms().saturating_sub(timestamp_ms),
                bytes,
            },
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Milestones> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn age(&self, snapshot: &Snapshot) -> Option<u64> {
        let now = now_ms();
        let stamp = snapshot.reference.block.timestamp_ms;
        let age = now.saturating_sub(stamp);
        (!snapshot.pools.is_empty()
            && stamp <= now.saturating_add(30_000)
            && age <= self.max_age_ms)
            .then_some(age)
    }

    fn may_reach_target(&self, state: &Milestones, snapshot: &Snapshot) -> bool {
        state.target.is_none()
            && !self.configured.is_empty()
            && snapshot.pools.len() >= self.configured.len()
            && state
                .last
                .as_ref()
                .is_none_or(|r| r.scope_hash != snapshot.reference.scope_hash)
    }

    fn observe(&self, snapshot: &Snapshot, elapsed: Duration) {
        if self.age(snapshot).is_none() {
            return;
        }
        let mut state = self.lock();
        state.first.get_or_insert(elapsed);
        // Snapshot validation rejects duplicate physical pools. Count only
        // configured identities, and skip unchanged scopes on later slots.
        if self.may_reach_target(&state, snapshot)
            && snapshot
                .pools
                .iter()
                .filter(|p| self.configured.contains(&p.pool_id))
                .count()
                == self.configured.len()
        {
            state.target = Some(elapsed);
        }
        state.last = Some(snapshot.reference.clone());
    }

    fn active<'a>(
        &self,
        state: &Milestones,
        snapshot: Option<&'a Snapshot>,
    ) -> Option<(&'a Snapshot, u64)> {
        let snapshot = snapshot?;
        if state.last.as_ref() != Some(&snapshot.reference) {
            return None;
        }
        Some((snapshot, self.age(snapshot)?))
    }
}

impl Parser {
    // Local gates only. Keep the stream -> store lock order used by
    // checked_current. An expired lease or suspended store has no current ref.
    fn with_visible_scope<T>(
        &self,
        key: &str,
        timing: &ChainTiming,
        read: impl FnOnce(Option<&Snapshot>) -> T,
    ) -> T {
        if *self.stream_stop.borrow() {
            return read(None);
        }
        if !timing.stream {
            let db = self.stores.get(key).and_then(|s| s.lock().ok());
            return read(db.as_ref().and_then(|db| db.current_ref()));
        }
        // Validate operator authorization outside both locks. The same slot
        // may be republished by a different WAL session while the catalog is
        // read. Recheck the exact source and the live gates after that I/O.
        let Some(chain) = self.config.config.chains.iter().find(|c| c.key == key) else {
            return read(None);
        };
        let store = &self.stores[key];
        let Some(source) = store
            .lock()
            .ok()
            .and_then(|db| db.current_ref().map(|s| s.source.clone()))
        else {
            return read(None);
        };
        let Ok(receipt) = self.authorized_receipt(chain, &source) else {
            return read(None);
        };
        let Ok(stream) = self.stream_statuses[key].lock() else {
            return read(None);
        };
        if *self.stream_stop.borrow()
            || stream.phase != "LIVE"
            || Self::check_receipt_session(&receipt, &stream).is_err()
        {
            return read(None);
        }
        let db = store.lock().ok();
        let snapshot = db.as_ref().and_then(|db| db.current_ref());
        read(snapshot.filter(|s| {
            s.source == source
                && stream.published_bank_slot == Some(s.reference.block.number_or_slot)
        }))
    }

    pub(super) fn observe_published_scope(&self, key: &str) {
        let Some(timing) = self.scope_timing.chains.get(key) else {
            return;
        };
        // Only a possible new milestone needs authorization on publication.
        // A later scrape always checks the full live receipt before exposing
        // the current reference, even if the scope has not changed.
        if timing.stream {
            let Ok(db) = self.stores[key].lock() else {
                return;
            };
            let Some(snapshot) = db.current_ref() else {
                return;
            };
            let mut state = timing.lock();
            if state.first.is_some() && !timing.may_reach_target(&state, snapshot) {
                state.last = Some(snapshot.reference.clone());
                return;
            }
        }
        self.with_visible_scope(key, timing, |snapshot| {
            if let Some(snapshot) = snapshot {
                timing.observe(snapshot, self.scope_timing.start.elapsed());
            }
        });
    }

    pub(super) fn append_scope_metrics(&self, output: &mut String) {
        for (key, timing) in &self.scope_timing.chains {
            self.with_visible_scope(key, timing, |snapshot| {
                let state = timing.lock();
                let active = timing.active(&state, snapshot);
                let count = active.map_or(0, |(s, _)| s.pools.len());
                let _ = writeln!(
                    output,
                    "xone_configured_scope_pool_count{{chain={key:?}}} {}",
                    timing.configured.len()
                );
                let _ = writeln!(
                    output,
                    "xone_active_scope_pool_count{{chain={key:?}}} {count}"
                );
                if let Some((snapshot, age)) = active {
                    let _ = writeln!(
                        output,
                        "xone_online_generation{{chain={key:?}}} {}",
                        snapshot.reference.online_generation
                    );
                    let _ = writeln!(
                        output,
                        "xone_online_state_age_seconds{{chain={key:?}}} {:.3}",
                        age as f64 / 1000.0
                    );
                    if let Some(base) = timing.baseline(&state, snapshot, age) {
                        let _ = writeln!(
                            output,
                            "xone_baseline_source_info{{chain={key:?},source={:?}}} 1",
                            base.source
                        );
                        let _ = writeln!(
                            output,
                            "xone_baseline_age_seconds{{chain={key:?}}} {:.3}",
                            base.age_ms as f64 / 1000.0
                        );
                        if let Some(bytes) = base.bytes {
                            let _ = writeln!(
                                output,
                                "xone_bounded_tail_bytes{{chain={key:?}}} {bytes}"
                            );
                        }
                    }
                }
                for (name, elapsed) in [
                    ("first_qualified_snapshot", state.first),
                    ("startup_to_target_scope_ready", state.target),
                    ("startup_to_live_subscription", state.subscribed),
                ] {
                    if let Some(elapsed) = elapsed {
                        let _ = writeln!(
                            output,
                            "xone_{name}_seconds{{chain={key:?}}} {:.9}",
                            elapsed.as_secs_f64()
                        );
                    }
                }
                if timing.stream {
                    let _ = writeln!(
                        output,
                        "xone_live_buffer_overflow_total{{chain={key:?}}} {}",
                        state.overflows
                    );
                }
            });
        }
    }
}
