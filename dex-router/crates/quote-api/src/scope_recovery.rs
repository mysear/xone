//! A control reply is a watermark, never a replacement for journal delivery.
use super::*;
use std::sync::Weak;
use tokio::sync::watch;
use xone_domain::SnapshotRef;

pub(super) type Catalog = BTreeMap<String, ChainScope>;
type Receipt = Option<Result<Outcome>>;

#[derive(Clone)]
pub(super) enum Outcome {
    Expanded(SnapshotRef),
    Retained,
}

#[derive(Default)]
pub(super) struct Quality {
    excluded: Vec<String>,
    pub truncated: bool,
}

impl Quality {
    pub fn retained(&self) -> bool {
        !self.excluded.is_empty()
    }

    // The cache identity and the quote must carry the same disclosure. A
    // retained quote still requires a new owner confirmation before reuse.
    pub fn bind(&self, object: &mut Value) {
        if self.retained() {
            object["scopeRecovery"] = json!({
                "status": "POOL_SCOPE_RETAINED", "excludedPoolIds": self.excluded,
            });
        }
        if self.truncated {
            object["scopeRecovery"]["searchTruncated"] = true.into();
        }
    }

    pub fn publish(&self, quality: &mut Value) {
        self.bind(quality);
        if self.truncated {
            quality["budgetExhausted"] = true.into();
            if let Some(reasons) = quality["budgetReasons"].as_array_mut() {
                reasons.push("SCOPE_SEARCH_LIMIT".into());
            } else {
                quality["budgetReasons"] = json!(["SCOPE_SEARCH_LIMIT"]);
            }
        }
    }
}

pub(super) struct ChainScope {
    paths: scope_paths::Index,
    active: Mutex<Weak<Flight>>,
    waiters: Semaphore,
}

struct Flight {
    anchor: SnapshotRef,
    ids: Vec<String>,
    receipt: watch::Receiver<Receipt>,
}

pub(super) fn catalog(config: &ConfigSnapshot) -> Catalog {
    let mut catalog = Catalog::new();
    if config.config.journal.state_control_sources.is_empty() {
        return catalog;
    }
    for chain in &config.config.chains {
        if chain.pools.is_empty() {
            continue;
        }
        catalog.insert(
            chain.key.clone(),
            ChainScope {
                paths: scope_paths::Index::new(chain),
                active: Mutex::default(),
                waiters: Semaphore::new(config.config.api.quote_concurrency),
            },
        );
    }
    catalog
}

impl ChainScope {
    // No detached writer. Dropping the last caller retires this slot, and
    // cancellation of the leader closes the channel for all current waiters.
    fn join(
        &self,
        anchor: &SnapshotRef,
        ids: Vec<String>,
    ) -> Result<(Arc<Flight>, Option<watch::Sender<Receipt>>)> {
        let mut active = self.active.lock().map_err(|_| err("CHAIN_NOT_READY"))?;
        if let Some(flight) = active.upgrade() {
            if flight.anchor != *anchor || flight.ids != ids {
                return Err(err("RATE_LIMITED"));
            }
            return Ok((flight, None));
        }
        let (tx, receipt) = watch::channel(None);
        let flight = Arc::new(Flight {
            anchor: anchor.clone(),
            ids,
            receipt,
        });
        *active = Arc::downgrade(&flight);
        Ok((flight, Some(tx)))
    }
}

fn forward(previous: &SnapshotRef, next: &SnapshotRef) -> bool {
    let before = &previous.block;
    let after = &next.block;
    before.chain_key == after.chain_key
        && previous.owner_service == next.owner_service
        && previous.owner_assignment_version == next.owner_assignment_version
        && previous.schema_version == next.schema_version
        && previous.canonical_epoch == next.canonical_epoch
        && next.writer_epoch >= previous.writer_epoch
        && next.journal_seq > previous.journal_seq
        && (after == before
            || (after.number_or_slot > before.number_or_slot
                && after.timestamp_ms >= before.timestamp_ms
                && after.hash != before.hash
                && (after.number_or_slot - before.number_or_slot != 1
                    || after.parent_hash == before.hash)))
}

fn applied(target: &SnapshotRef, current: &SnapshotRef) -> bool {
    current == target
        || (forward(target, current)
            && current.writer_epoch == target.writer_epoch
            && current.online_generation == target.online_generation
            && current.scope_hash == target.scope_hash
            && current.adapter_set_hash == target.adapter_set_hash)
}

impl Api {
    pub(super) async fn ensure_quote_scope(
        &self,
        view: Arc<QuoteView>,
        pair: (&str, &str, xone_routing::Budget),
        deadline: Instant,
    ) -> Result<(Arc<QuoteView>, Quality)> {
        let chain = &view.reference.block.chain_key;
        let Some(scope) = self.scope_recovery.get(chain) else {
            return Ok((view, Quality::default()));
        };
        let scope_paths::Demand {
            ids: missing,
            truncated,
        } = scope
            .paths
            .missing(&view, pair.0, pair.1, &pair.2, deadline)?;
        let mut quality = Quality {
            truncated,
            ..Quality::default()
        };
        if missing.is_empty() {
            return Ok((view, quality));
        }
        if missing.len() > 1024 {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        self.check_view(&view)?;
        let _permit = scope
            .waiters
            .try_acquire()
            .map_err(|_| err("RATE_LIMITED"))?;
        let (flight, leader) = scope.join(&view.reference, missing)?;
        drop(view);
        let chain = &flight.anchor.block.chain_key;
        let timeout = Duration::from_millis(self.config.config.journal.request_timeout_ms);
        let limit = deadline.min(Instant::now() + timeout);
        tokio::time::timeout_at(limit.into(), async {
            let receipt = if let Some(tx) = leader {
                let result = self
                    .request_pool_scope(&flight.anchor, &flight.ids, limit)
                    .await;
                tx.send_replace(Some(result.clone()));
                result?
            } else {
                let mut rx = flight.receipt.clone();
                rx.changed().await.map_err(|_| err("CHAIN_NOT_READY"))?;
                let receipt = rx.borrow_and_update().clone();
                receipt.ok_or_else(|| err("CHAIN_NOT_READY"))??
            };
            if Instant::now() >= limit {
                return Err(err("BUDGET_EXHAUSTED"));
            }
            let Outcome::Expanded(target) = receipt else {
                let current = self.acquire_quote_view(chain)?;
                if current.reference != flight.anchor {
                    return Err(err("CHAIN_NOT_READY"));
                }
                self.check_view(&current)?;
                quality.excluded = flight.ids.clone();
                return Ok((current, quality));
            };
            if !forward(&flight.anchor, &target)
                || target.block != flight.anchor.block
                || target.writer_epoch != flight.anchor.writer_epoch
                || target.online_generation <= flight.anchor.online_generation
                || target.scope_hash == flight.anchor.scope_hash
            {
                return Err(err("CHAIN_NOT_READY"));
            }
            loop {
                // Do not retain the old pool bank while waiting. A replica
                // with a one-view budget must be able to admit the new view.
                if self
                    .replica
                    .last_reference(chain)?
                    .is_some_and(|r| r.journal_seq >= target.journal_seq)
                {
                    let current = self.acquire_quote_view(chain)?;
                    self.check_view(&current)?;
                    if !applied(&target, &current.reference)
                        || flight
                            .ids
                            .iter()
                            .any(|id| current.graph.pool_position(id).is_none())
                    {
                        return Err(err("CHAIN_NOT_READY"));
                    }
                    return Ok((current, quality));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| err("BUDGET_EXHAUSTED"))?
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod queue_tests;
