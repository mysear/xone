//! A suspended Router can wait for the one complete Bank already being
//! published. The notification alone never authorizes a read.
use super::*;
use crate::owner_scope::{child_slot, direct_block_child, direct_child};
use crate::service::normal_stream::LivePublication;
use tokio::time::Instant;

const BANK_WAIT_TIMEOUT: &str = "BANK_WAIT_TIMEOUT";

pub(super) struct VerifiedPath {
    session: StreamStatus,
    epoch: u64,
    published: SnapshotRef,
    path: PathSource,
}

enum PathSource {
    Ready(Arc<crate::rpc::HeadPath>),
    Prefetched(Arc<crate::rpc::HeadPath>),
    Loading(tokio::task::JoinSet<Option<crate::rpc::HeadPath>>),
}

pub(super) struct HandoffHead {
    epoch: u64,
    session_id: String,
    first_bank: BlockRef,
    path: PathSource,
}

#[derive(Clone)]
pub(super) struct RetainedPublication {
    pub reference: SnapshotRef,
    pub session: StreamStatus,
    pub epoch: u64,
    pub target_slot: u64,
}

impl VerifiedPath {
    #[cfg(test)]
    pub(super) fn verified_for(
        &mut self, session: &StreamStatus, epoch: u64, current: &SnapshotRef,
    ) -> Option<Arc<crate::rpc::HeadPath>> {
        self.matches(session, epoch, current).then(|| self.ready()).flatten()
    }

    fn ready(&mut self) -> Option<Arc<crate::rpc::HeadPath>> {
        // Neither publication nor a HEAD request waits for speculative RPC.
        if let PathSource::Loading(task) = &mut self.path {
            let path = task.try_join_next()?.ok()??;
            self.path = PathSource::Prefetched(Arc::new(path));
        }
        match &self.path {
            PathSource::Ready(path) | PathSource::Prefetched(path) => Some(path.clone()),
            PathSource::Loading(_) => None,
        }
    }

    fn matches(&self, session: &StreamStatus, epoch: u64, current: &SnapshotRef) -> bool {
        let old = &self.published;
        self.epoch == epoch && session.same_publication_session(&self.session)
            && old.writer_epoch == current.writer_epoch
            && old.canonical_epoch == current.canonical_epoch
            && old.owner_assignment_version == current.owner_assignment_version
            && old.owner_service == current.owner_service
            && old.scope_hash == current.scope_hash
            && old.adapter_set_hash == current.adapter_set_hash
            && old.schema_version == current.schema_version
            && (old == current || (old.block.number_or_slot < current.block.number_or_slot
                && old.journal_seq < current.journal_seq
                && old.online_generation < current.online_generation))
    }
}

fn wait_ms(headers: &HeaderMap) -> Option<u64> {
    let all = headers.get_all("x-xone-wait-bank-ms");
    let mut values = all.iter();
    let raw = values.next()?.to_str().ok()?;
    if values.next().is_some() || raw.len() > 3 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok().filter(|ms| (1..=100).contains(ms))
}

pub(super) fn head_budget_ms(headers: &HeaderMap) -> Option<u64> {
    let all = headers.get_all("x-xone-head-budget-ms");
    let mut values = all.iter();
    let raw = values.next()?.to_str().ok()?;
    if values.next().is_some()
        || raw.is_empty()
        || raw.len() > 5
        || (raw.len() > 1 && raw.starts_with('0'))
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    raw.parse().ok().filter(|ms| (1..=60_000).contains(ms))
}

impl StreamStatus {
    pub(super) fn publishing_bank(&self) -> bool {
        self.session_committed
            && self.last_error.is_empty()
            && self.complete_bank_slot.zip(self.published_bank_slot)
                .is_some_and(|(next, old)| next > old)
            && matches!(
                self.phase.as_str(),
                "ASSEMBLING_UNCERTAIN" | "AWAITING_FINALIZED_WITNESS" |
                "VALIDATING_BANK" | "PUBLISHING_BANK" | "CHECKPOINTING_BANK"
            )
    }

    fn same_publication_session(&self, pending: &Self) -> bool {
        self.phase == "LIVE"
            && self.session_committed
            && self.last_error.is_empty()
            && self.same_session(pending)
    }

    fn same_session(&self, pending: &Self) -> bool {
        self.session_id == pending.session_id
            && self.source_id == pending.source_id
            && self.wal_generation == pending.wal_generation
            && self.catalog_identity == pending.catalog_identity
    }

    fn finished_bank(&self, pending: &Self) -> bool {
        self.same_publication_session(pending)
            && self.complete_bank_slot == pending.complete_bank_slot
            && self.published_bank_slot == pending.complete_bank_slot
    }
}

impl Parser {
    #[allow(clippy::too_many_arguments)]
    fn validate_retained_publication(
        &self,
        key: &str,
        status: &StreamStatus,
        live: &LivePublication,
        epoch: u64,
        target_slot: u64,
        snapshot: &Snapshot,
        evidence: &StreamEvidence,
    ) -> Result<()> {
        if live.epoch != epoch
            || !status.publishing_bank()
            || live.session_id != status.session_id
            || live.source_id != status.source_id
            || live.wal_generation != status.wal_generation
            || live.catalog_identity != status.catalog_identity
            || status.published_bank_slot != Some(live.reference.block.number_or_slot)
            || status.complete_bank_slot != Some(target_slot)
            || target_slot <= live.reference.block.number_or_slot
            || *self.stream_stop.borrow()
        {
            return Err(err("CHAIN_NOT_READY"));
        }
        if !self.retained_reference_is_fresh(key, &live.reference) {
            return Err(err("CHAIN_NOT_READY"));
        }
        if snapshot.reference != live.reference
            && !crate::owner_scope::retained_scope_child(&live.reference, &snapshot.reference, target_slot)
        {
            return Err(err("CHAIN_NOT_READY"));
        }
        if evidence.session_id != status.session_id
            || evidence.source_id != status.source_id
            || evidence.wal_generation != status.wal_generation
            || evidence.catalog_identity != status.catalog_identity
        {
            return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
        }
        if snapshot.reference == live.reference {
            Self::check_receipt_session(evidence, status)?;
        } else if evidence.wal_cursor <= status.committed_cursor {
            return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
        }
        Ok(())
    }

    fn retained_reference_is_fresh(&self, key: &str, reference: &SnapshotRef) -> bool {
        let now = now_ms();
        reference.block.timestamp_ms <= now.saturating_add(30000)
            && now.saturating_sub(reference.block.timestamp_ms)
                <= self.config.config.baseline_age_ms(key)
    }

    fn retained_publication_embedded(
        &self,
        key: &str,
        chain: &Chain,
    ) -> Result<RetainedPublication> {
        let source = self.stores[key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .current()
            .ok_or_else(|| err("CHAIN_NOT_READY"))?
            .source;
        let evidence = self.authorized_receipt(chain, &source)?;
        let status_slot = self
            .stream_statuses
            .get(key)
            .ok_or_else(|| err("STREAM_NOT_CONFIGURED"))?;
        let signal = self
            .bank_signals
            .get(key)
            .ok_or_else(|| err("CHAIN_NOT_READY"))?;
        // Keep the store and status snapshots in one synchronous critical section
        // after the directory receipt has been read. This prevents the proof from
        // validating a receipt against a snapshot that changed between checks.
        let status = status_slot
            .lock()
            .map_err(|_| err("STREAM_STATUS_LOCK"))?;
        let store = self.stores[key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        let epoch = *signal.borrow();
        if !status.publishing_bank() {
            return Err(err("CHAIN_NOT_READY"));
        }
        let live = status
            .last_live_publication
            .clone()
            .ok_or_else(|| err("CHAIN_NOT_READY"))?;
        let target_slot = status.complete_bank_slot.ok_or_else(|| err("CHAIN_NOT_READY"))?;
        let snapshot = store.current().ok_or_else(|| err("CHAIN_NOT_READY"))?;
        if snapshot.source != source {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        if self.config.config.yellowstone.contains_key(key) {
            store.check_embedded_scope(None)?;
        }
        self.validate_retained_publication(
            key, &status, &live, epoch, target_slot, &snapshot, &evidence,
        )?;
        if snapshot.reference == live.reference {
            store.check_retained_scope(&live.reference, target_slot, &chain.genesis_hash)?;
        } else {
            store.check_scope_snapshot(&snapshot.reference)?;
        }
        if *self.bank_signals[key].borrow() != epoch || *self.stream_stop.borrow() {
            return Err(err("CHAIN_NOT_READY"));
        }
        Ok(RetainedPublication {
            reference: live.reference,
            session: status.clone(),
            epoch,
            target_slot,
        })
    }

    pub(super) async fn retained_publication(&self, key: &str) -> Result<RetainedPublication> {
        let chain = self
            .config
            .config
            .chains
            .iter()
            .find(|chain| chain.key == key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        if self.control.get().is_none() {
            return self.retained_publication_embedded(key, chain);
        }
        let status = self.stream_status(key)?;
        if !status.publishing_bank() {
            return Err(err("CHAIN_NOT_READY"));
        }
        let live = status
            .last_live_publication
            .clone()
            .ok_or_else(|| err("CHAIN_NOT_READY"))?;
        let epoch = *self
            .bank_signals
            .get(key)
            .ok_or_else(|| err("CHAIN_NOT_READY"))?
            .borrow();
        let target_slot = status.complete_bank_slot.ok_or_else(|| err("CHAIN_NOT_READY"))?;
        let snapshot = {
            let store = self.stores[key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if store.prepared()?.is_some() {
                return Err(err("CHAIN_NOT_READY"));
            }
            store.current().ok_or_else(|| err("CHAIN_NOT_READY"))?
        };
        let evidence = self.authorized_receipt(chain, &snapshot.source)?;
        self.validate_retained_publication(key, &status, &live, epoch, target_slot, &snapshot, &evidence)?;
        let writer = tokio::time::timeout(
            Duration::from_millis(self.config.config.control.renewal_ms),
            self.writers[key].lock(),
        )
        .await
        .map_err(|_| err("CHAIN_NOT_READY"))?;
        let lease = writer.as_ref().as_ref().map(|writer| writer.lease.clone());
        drop(writer);
        self.check_owner_authority(chain, lease.as_ref()).await?;
        let pg = self.control.get().expect("PG control is required here");
        let lease_ref = lease.as_ref().ok_or_else(|| err("CHAIN_NOT_READY"))?;
        tokio::time::timeout(
            Duration::from_millis(self.config.config.control.renewal_ms),
            pg.check_committed_reference(lease_ref, &snapshot.reference),
        )
        .await
        .map_err(|_| err("CONTROL_DEADLINE"))??;
        {
            let db = self.stores[key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if self.config.config.yellowstone.contains_key(key) {
                db.check_scope_snapshot(&snapshot.reference)?;
            } else if db
                .persisted_snapshot()?
                .is_none_or(|actual| actual.reference != snapshot.reference)
            {
                return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
            }
        }
        self.check_owner_authority(chain, lease.as_ref()).await?;
        let pg = self.control.get().expect("PG control is required here");
        tokio::time::timeout(
            Duration::from_millis(self.config.config.control.renewal_ms),
            pg.check_committed_reference(lease_ref, &snapshot.reference),
        )
        .await
        .map_err(|_| err("CONTROL_DEADLINE"))??;
        let final_status = self.stream_status(key)?;
        let final_current = {
            let store = self.stores[key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if store.prepared()?.is_some() {
                return Err(err("CHAIN_NOT_READY"));
            }
            store.current().ok_or_else(|| err("CHAIN_NOT_READY"))?
        };
        let final_evidence = self.authorized_receipt(chain, &final_current.source)?;
        self.validate_retained_publication(
            key, &final_status, &live, epoch, target_slot, &final_current, &final_evidence,
        )?;
        let final_scope_valid = self
            .stores[key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))
            .and_then(|db| {
                if self.config.config.yellowstone.contains_key(key) {
                    db.check_scope_snapshot(&final_current.reference)
                } else if db
                    .persisted_snapshot()?
                    .is_none_or(|actual| actual.reference != final_current.reference)
                {
                    Err(err("SCOPE_READY_REFERENCE_CHANGED"))
                } else {
                    Ok(())
                }
            })
            .is_ok();
        if !final_scope_valid
            || *self.bank_signals[key].borrow() != epoch
            || *self.stream_stop.borrow()
        {
            return Err(err("CHAIN_NOT_READY"));
        }
        Ok(RetainedPublication {
            reference: live.reference,
            session: final_status,
            epoch,
            target_slot,
        })
    }

    pub(super) fn prefetch_handoff_head(
        &self, chain: &Chain, previous: &SnapshotRef, session_id: &str, first_bank: &BlockRef,
    ) -> Option<HandoffHead> {
        let key = &chain.key;
        let mut signal = self.bank_signals.get(key)?.subscribe();
        let epoch = *signal.borrow();
        let old = self.stream_status(key).ok()?;
        // Only a successful live HEAD can initiate another prefetch. A
        // completed speculative read must never fund the next handoff.
        let paths = self.head_paths.lock().ok()?;
        let prior = paths.get(key)?;
        if old.session_id == session_id || *self.stream_stop.borrow()
            || !matches!(prior.path, PathSource::Ready(_)) || !prior.matches(&old, epoch, previous)
        {
            return None;
        }
        drop(paths);
        let mut stop = self.stream_stop.subscribe();
        let rpc = self.rpc.clone();
        let config = &self.config.config;
        let max_age = config.baseline_age_ms(key);
        let deadline = Instant::now() + Duration::from_millis(config.journal.request_timeout_ms);
        let chain = chain.clone();
        let bank = first_bank.clone();
        // Dropping a rejected handoff or replacing the entry aborts this task.
        let mut task = tokio::task::JoinSet::new();
        task.spawn(async move {
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => None,
                _ = signal.wait_for(|value| *value != epoch) => None,
                result = rpc.quote_head_path(&chain, &bank, max_age, deadline, None) =>
                    result.ok().map(|(_, path)| path),
            }
        });
        Some(HandoffHead {
            epoch, session_id: session_id.into(), first_bank: first_bank.clone(),
            path: PathSource::Loading(task),
        })
    }

    pub(super) fn publish_handoff_head(
        &self, key: &str, pending: HandoffHead, live: &StreamStatus, published: SnapshotRef,
    ) {
        if live.phase != "LIVE" || !live.session_committed || !live.last_error.is_empty()
            || live.session_id != pending.session_id || published.block != pending.first_bank
            || live.published_bank_slot != Some(published.block.number_or_slot)
            || *self.bank_signals[key].borrow() != pending.epoch || *self.stream_stop.borrow()
        {
            return;
        }
        if let Ok(mut paths) = self.head_paths.lock() {
            paths.insert(key.into(), VerifiedPath {
                session: live.clone(), epoch: pending.epoch, published, path: pending.path,
            });
        }
    }

    pub(super) async fn observed_quote_head(
        &self,
        chain: &Chain,
        headers: &HeaderMap,
        deadline: Instant,
        stage: &mut &'static str,
    ) -> Result<(SnapshotRef, BlockRef)> {
        let key = &chain.key;
        let max_age = self.config.config.baseline_age_ms(key);
        let request_deadline = head_budget_ms(headers).map(|_| deadline);
        let mut timed_out_retained = None;
        // A read which starts LIVE has not spent its one notification wait.
        // Pin the session and revocation counter across both RPC calls.
        let guard = match wait_ms(headers).zip(self.bank_signals.get(key)) {
            Some((_, signal)) => {
                let epoch = *signal.borrow();
                let start = self.stream_status(key)?;
                if start.publishing_bank() {
                    // The store may already hold the target during checkpointing.
                    // Bind the wait to the pending slot, not to a presumed
                    // predecessor (Solana can skip slots).
                    match self
                        .read_after_bank_with_deadline(
                            key,
                            headers,
                            Some(&start),
                            stage,
                            &mut None,
                            request_deadline,
                        )
                        .await
                    {
                        Ok(snapshot) => {
                            let live = self.stream_status(key)?;
                            if !live.finished_bank(&start)
                                || Some(snapshot.reference.block.number_or_slot) != start.complete_bank_slot
                                || *signal.borrow() != epoch
                                || *self.stream_stop.borrow()
                            {
                                return Err(err("CHAIN_NOT_READY"));
                            }
                            Some((signal, epoch, live, Some(snapshot.reference)))
                        }
                        Err(error) if error.0 == BANK_WAIT_TIMEOUT => {
                            let target_slot = start.complete_bank_slot.ok_or_else(|| error.clone())?;
                            let parent = start
                                .last_live_publication
                                .as_ref()
                                .map(|publication| publication.reference.clone())
                                .ok_or_else(|| err("CHAIN_NOT_READY"))?;
                            timed_out_retained = Some(match self.retained_publication(key).await {
                                Ok(retained)
                                    if retained.session.same_session(&start)
                                        && retained.target_slot == target_slot
                                        && retained.epoch == epoch => retained,
                                _ => {
                                    if !self.retained_reference_is_fresh(key, &parent) {
                                        return Err(err("CHAIN_NOT_READY"));
                                    }
                                    let current = self.checked_current(key).await?;
                                    let live = self.stream_status(key)?;
                                    if !direct_child(&parent, &current.reference)
                                        || current.reference.block.number_or_slot != target_slot
                                        || !live.same_publication_session(&start)
                                        || live.published_bank_slot != Some(target_slot)
                                        || *signal.borrow() != epoch
                                        || *self.stream_stop.borrow()
                                    {
                                        return Err(err("CHAIN_NOT_READY"));
                                    }
                                    RetainedPublication {
                                        reference: parent,
                                        session: start.clone(),
                                        epoch,
                                        target_slot,
                                    }
                                }
                            });
                            Some((signal, epoch, start, None))
                        }
                        Err(error) => return Err(error),
                    }
                } else {
                    (start.phase == "LIVE" && start.session_committed && start.last_error.is_empty())
                        .then_some((signal, epoch, start, None))
                }
            }
            None => None,
        };
        let Some((signal, epoch, start, waited)) = guard else {
            let before = self
                .read_after_bank_with_deadline(
                    key,
                    headers,
                    None,
                    stage,
                    &mut None,
                    request_deadline,
                )
                .await?
                .reference;
            *stage = "first_rpc";
            let head = self.rpc.quote_head(chain, &before.block, max_age, deadline).await?;
            *stage = "final_check";
            if self.checked_current(key).await?.reference != before {
                return Err(err("QUOTE_HEAD_UNAVAILABLE"));
            }
            return Ok((before, head));
        };
        let check_session = |reference: &SnapshotRef| -> Result<()> {
            let status = self.stream_status(key)?;
            if !status.same_publication_session(&start)
                || status.published_bank_slot != Some(reference.block.number_or_slot)
                || *signal.borrow() != epoch
                || *self.stream_stop.borrow()
            {
                return Err(err("QUOTE_HEAD_UNAVAILABLE"));
            }
            Ok(())
        };
        let (before, advanced) = if let Some(retained) = timed_out_retained.as_ref() {
            (retained.reference.clone(), false)
        } else if let Some(reference) = waited {
            // Already consumed the one permitted publication. Reuse only
            // the verified interior and check the fresh boundaries below.
            (reference, true)
        } else {
            let mut initial_pending_target = None;
            let mut initial_pending_reference = None;
            match self
                .initial_live_reference(
                    key,
                    headers,
                    &start,
                    epoch,
                    stage,
                    &mut initial_pending_target,
                    &mut initial_pending_reference,
                    request_deadline,
                )
                .await
            {
                Ok(value) => value,
                Err(error) if error.0 == BANK_WAIT_TIMEOUT => {
                    let target_slot = initial_pending_target.ok_or_else(|| error.clone())?;
                    let parent = initial_pending_reference.ok_or_else(|| error.clone())?;
                    timed_out_retained = Some(match self.retained_publication(key).await {
                        Ok(retained)
                            if retained.session.same_session(&start)
                                && retained.target_slot == target_slot
                                && retained.epoch == epoch => retained,
                        _ => {
                            if !self.retained_reference_is_fresh(key, &parent) {
                                return Err(err("QUOTE_HEAD_UNAVAILABLE"));
                            }
                            let current = self
                                .checked_current(key)
                                .await
                                .map_err(|_| err("QUOTE_HEAD_UNAVAILABLE"))?;
                            let status = self.stream_status(key)?;
                            if !direct_child(&parent, &current.reference)
                                || current.reference.block.number_or_slot != target_slot
                                || !status.same_publication_session(&start)
                                || status.published_bank_slot != Some(target_slot)
                                || *self.bank_signals[key].borrow() != epoch
                                || *self.stream_stop.borrow()
                            {
                                return Err(err("QUOTE_HEAD_UNAVAILABLE"));
                            }
                            RetainedPublication {
                                reference: parent,
                                session: start.clone(),
                                epoch,
                                target_slot,
                            }
                        }
                    });
                    (timed_out_retained.as_ref().unwrap().reference.clone(), false)
                }
                Err(error) => return Err(error),
            }
        };
        if advanced {
            check_session(&before)?;
        }
        *stage = "first_rpc";
        let prior = self.head_paths.lock().map_err(|_| err("STATE_LOCK_POISONED"))?
            .get_mut(key).filter(|entry| entry.matches(&start, epoch, &before))
            .and_then(VerifiedPath::ready);
        let save = |published: &SnapshotRef, path| -> Result<()> {
            self.head_paths.lock().map_err(|_| err("STATE_LOCK_POISONED"))?
                .insert(key.clone(), VerifiedPath {
                    session: start.clone(), epoch, published: published.clone(), path: PathSource::Ready(Arc::new(path)),
                });
            Ok(())
        };
        let (head, path) = self.rpc.quote_head_path(
            chain, &before.block, max_age, deadline, prior.as_deref(),
        ).await?;
        *stage = "post_rpc_check";
        let mut retained_after = None;
        let mut rebound = false;
        let after = if advanced {
            // The first read already crossed the permitted publication.
            self.checked_current(key).await?.reference
        } else if let Some(retained) = timed_out_retained.as_ref() {
            match self.retained_publication(key).await {
                Ok(proof) if proof.reference == before
                    && proof.epoch == retained.epoch
                    && proof.target_slot == retained.target_slot
                    && proof.session.same_session(&retained.session) => {
                    retained_after = Some(proof);
                    before.clone()
                }
                _ => {
                    let current = self
                        .checked_current(key)
                        .await
                        .map_err(|_| err("QUOTE_HEAD_UNAVAILABLE"))?;
                    let status = self.stream_status(key)?;
                    if !direct_child(&before, &current.reference)
                        || current.reference.block.number_or_slot != retained.target_slot
                        || !status.same_publication_session(&retained.session)
                        || status.published_bank_slot != Some(retained.target_slot)
                        || *signal.borrow() != retained.epoch
                        || *self.stream_stop.borrow()
                    {
                        return Err(err("QUOTE_HEAD_UNAVAILABLE"));
                    }
                    rebound = true;
                    current.reference
                }
            }
        } else {
            let mut timed_out_slot = None;
            match self
                .read_after_bank_with_deadline(
                    key,
                    headers,
                    None,
                    stage,
                    &mut timed_out_slot,
                    request_deadline,
                )
                .await
            {
                Ok(snapshot) => snapshot.reference,
                Err(error) if error.0 == BANK_WAIT_TIMEOUT => {
                    let proof = self.retained_publication(key).await?;
                    if proof.reference != before || proof.epoch != epoch
                        || Some(proof.target_slot) != timed_out_slot
                        || !proof.session.same_session(&start)
                    {
                        return Err(err("QUOTE_HEAD_UNAVAILABLE"));
                    }
                    retained_after = Some(proof);
                    before.clone()
                }
                Err(error) => return Err(error),
            }
        };
        if let Some(proof) = retained_after {
            if proof.reference != after {
                return Err(err("QUOTE_HEAD_UNAVAILABLE"));
            }
            save(&before, path)?;
            return Ok((before, head));
        }
        if !rebound {
            check_session(&after)?;
        }
        if before == after {
            save(&before, path)?;
            return Ok((before, head));
        }
        if advanced || !direct_child(&before, &after) {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        // Re-read against the actual child. If the confirmed head moved,
        // require a direct hash link even across empty Solana slots.
        *stage = "second_rpc";
        let (fresh, path) = self.rpc.quote_head_path(
            chain, &after.block, max_age, deadline, Some(&path),
        ).await?;
        *stage = "final_check";
        if (fresh != head && !direct_block_child(&head, &fresh))
            || self.checked_current(key).await?.reference != after
        {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        check_session(&after)?;
        save(&after, path)?;
        Ok((after, fresh))
    }

    #[allow(clippy::too_many_arguments)]
    async fn initial_live_reference(
        &self,
        key: &str,
        headers: &HeaderMap,
        start: &StreamStatus,
        epoch: u64,
        stage: &mut &'static str,
        pending_target: &mut Option<u64>,
        pending_reference: &mut Option<SnapshotRef>,
        request_deadline: Option<Instant>,
    ) -> Result<(SnapshotRef, bool)> {
        // This untrusted reference is only a continuity constraint. Always
        // perform the full owner and storage checks on the snapshot we use.
        let parent = self.stores[key].lock().map_err(|_| err("STATE_LOCK_POISONED"))?
            .current_ref().map(|s| s.reference.clone()).ok_or_else(|| err("CHAIN_NOT_READY"))?;
        if start.published_bank_slot != Some(parent.block.number_or_slot) {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        let mut publishing = None;
        let (before, advanced) = match self.checked_current_for_read(key, Some(&mut publishing)).await {
            Ok(current) => {
                let advanced = current.reference != parent;
                (current.reference, advanced)
            }
            Err(error) => {
                let Some(pending) = publishing else { return Err(error) };
                if !pending.same_session(start)
                    || pending.published_bank_slot != start.published_bank_slot
                    || !pending.complete_bank_slot.is_some_and(|slot| child_slot(&parent.block, slot))
                    || *self.bank_signals[key].borrow() != epoch
                    || *self.stream_stop.borrow()
                {
                    return Err(error);
                }
                *pending_reference = Some(parent.clone());
                *stage = "first_wait";
                let snapshot = self
                    .read_after_bank_with_deadline(
                        key,
                        headers,
                        Some(&pending),
                        stage,
                        pending_target,
                        request_deadline,
                    )
                    .await?;
                (snapshot.reference, true)
            }
        };
        if advanced && !direct_child(&parent, &before) {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        Ok((before, advanced))
    }

    pub(super) fn cancel_bank_wait(&self, key: &str) {
        if let Some(signal) = self.bank_signals.get(key) {
            signal.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        }
    }

    pub(super) async fn current_after_bank(&self, key: &str, headers: &HeaderMap) -> Result<Snapshot> {
        let mut stage = "baseline";
        self.read_after_bank(key, headers, None, &mut stage, &mut None)
            .await
            .map_err(|error| {
                if error.0 == BANK_WAIT_TIMEOUT {
                    err("CHAIN_NOT_READY")
                } else {
                    error
                }
            })
    }

    async fn read_after_bank(
        &self,
        key: &str,
        headers: &HeaderMap,
        expected: Option<&StreamStatus>,
        stage: &mut &'static str,
        timed_out_slot: &mut Option<u64>,
    ) -> Result<Snapshot> {
        self.read_after_bank_with_deadline(key, headers, expected, stage, timed_out_slot, None)
            .await
    }

    async fn read_after_bank_with_deadline(
        &self,
        key: &str,
        headers: &HeaderMap,
        expected: Option<&StreamStatus>,
        stage: &mut &'static str,
        timed_out_slot: &mut Option<u64>,
        request_deadline: Option<Instant>,
    ) -> Result<Snapshot> {
        let Some((ms, signal)) = wait_ms(headers).zip(self.bank_signals.get(key))
            .filter(|_| self.source.is_none() && self.config.config.service.mode == "rpc")
        else {
            return self.checked_current(key).await;
        };
        let wait_deadline = Instant::now()
            + Duration::from_millis(ms.min(self.config.config.journal.request_timeout_ms));
        let deadline = request_deadline.map_or(wait_deadline, |outer| outer.min(wait_deadline));
        let mut stop = self.stream_stop.subscribe();
        let mut changed = signal.subscribe();
        let epoch = *changed.borrow_and_update();
        let start = self.stream_status(key)?;
        let mut parent = None;
        let pending = if start.phase == "LIVE" && expected.is_none()
            && start.session_committed && start.last_error.is_empty()
        {
            // An owner check can cross into publication after our first LIVE
            // observation. Pin only the reference, never a fallback snapshot.
            let reference = self.stores[key].lock().map_err(|_| err("STATE_LOCK_POISONED"))?
                .current_ref().map(|snapshot| snapshot.reference.clone());
            let mut marker = None;
            match self.checked_current_for_read(key, Some(&mut marker)).await {
                Ok(snapshot) => return Ok(snapshot),
                Err(error) => {
                    let (Some(target), Some(reference)) = (marker, reference) else {
                        return Err(error);
                    };
                    if !target.same_session(&start)
                        || target.published_bank_slot != start.published_bank_slot
                        || start.published_bank_slot != Some(reference.block.number_or_slot)
                        || !target.complete_bank_slot.is_some_and(|slot| child_slot(&reference.block, slot))
                        || *changed.borrow() != epoch || Instant::now() >= deadline
                    {
                        return Err(error);
                    }
                    parent = Some(reference);
                    target
                }
            }
        } else {
            start
        };
        if let Some(target) = expected {
            if pending.finished_bank(target) {
                *stage = "after_wait_check";
                let snapshot = self.checked_current(key).await?;
                if Some(snapshot.reference.block.number_or_slot) != target.complete_bank_slot
                    || !self.stream_status(key)?.finished_bank(target)
                    || *changed.borrow() != epoch || *stop.borrow()
                {
                    return Err(err("CHAIN_NOT_READY"));
                }
                return Ok(snapshot);
            }
            if !pending.publishing_bank() || !pending.same_session(target)
                || pending.complete_bank_slot != target.complete_bank_slot
                || pending.published_bank_slot != target.published_bank_slot
            {
                return Err(err("CHAIN_NOT_READY"));
            }
        }
        if !pending.publishing_bank() {
            return self.checked_current(key).await;
        }
        if *stop.borrow() {
            return Err(err("CHAIN_NOT_READY"));
        }
        *stage = if *stage == "post_rpc_check" { "post_rpc_wait" } else { "first_wait" };
        tokio::select! {
            biased;
            _ = stop.changed() => return Err(err("CHAIN_NOT_READY")),
            _ = tokio::time::sleep_until(deadline) => {
                *timed_out_slot = pending.complete_bank_slot;
                return Err(err(BANK_WAIT_TIMEOUT));
            },
            result = changed.changed() => result.map_err(|_| err("CHAIN_NOT_READY"))?,
        }
        let revoked = *changed.borrow() != epoch;
        if Instant::now() >= deadline || revoked || !self.stream_status(key)?.finished_bank(&pending) {
            return Err(err("CHAIN_NOT_READY"));
        }
        *stage = "after_wait_check";
        // The header bounds notification only. Authority and storage checks
        // retain their own deadlines and must still validate this publication.
        let snapshot = self.checked_current(key).await?;
        let revoked = *changed.borrow() != epoch || *stop.borrow();
        if revoked
            || parent.as_ref().is_some_and(|old| !direct_child(old, &snapshot.reference))
            || Some(snapshot.reference.block.number_or_slot) != pending.complete_bank_slot
            || !self.stream_status(key)?.finished_bank(&pending)
        {
            return Err(err("CHAIN_NOT_READY"));
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::normal_stream::LivePublication;

    #[test]
    fn live_publication_record_survives_publishing_until_epoch_changes() {
        let reference = SnapshotRef {
            block: BlockRef {
                chain_key: "solana:localnet".into(),
                number_or_slot: 100,
                hash: "a".into(),
                parent_hash: "z".into(),
                timestamp_ms: 1000,
            },
            canonical_epoch: 1,
            journal_seq: 4,
            schema_version: 1,
            adapter_set_hash: "adapters".into(),
            online_generation: 9,
            scope_hash: "pools".into(),
            writer_epoch: 1,
            owner_service: "parser".into(),
            owner_assignment_version: 1,
        };
        let mut status = StreamStatus {
            phase: "LIVE".into(),
            session_id: "session".into(),
            source_id: "source".into(),
            wal_generation: 7,
            session_committed: true,
            published_bank_slot: Some(100),
            last_live_publication: Some(LivePublication {
                reference,
                session_id: "session".into(),
                source_id: "source".into(),
                wal_generation: 7,
                catalog_identity: "catalog".into(),
                epoch: 3,
            }),
            catalog_identity: "catalog".into(),
            ..Default::default()
        };
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(101);
        assert!(status.publishing_bank());
        assert_eq!(status.last_live_publication.as_ref().unwrap().epoch, 3);
        status.last_live_publication.as_mut().unwrap().epoch = 4;
        assert_ne!(status.last_live_publication.as_ref().unwrap().epoch, 3);
    }

    #[test]
    fn direct_child_must_advance_one_generation_in_the_same_scope() {
        let parent = SnapshotRef {
            block: BlockRef {
                chain_key: "solana:localnet".into(),
                number_or_slot: 100,
                hash: "a".into(),
                parent_hash: "z".into(),
                timestamp_ms: 1000,
            },
            canonical_epoch: 1,
            journal_seq: 4,
            schema_version: 1,
            adapter_set_hash: "adapters".into(),
            online_generation: 9,
            scope_hash: "pools".into(),
            writer_epoch: 1,
            owner_service: "parser".into(),
            owner_assignment_version: 1,
        };
        let mut child = parent.clone();
        child.block.number_or_slot += 1;
        child.block.parent_hash = parent.block.hash.clone();
        child.block.hash = "b".into();
        child.journal_seq += 1;
        child.online_generation += 1;
        assert!(direct_child(&parent, &child));
        for generation in [8, 9, 11] {
            child.online_generation = generation;
            assert!(!direct_child(&parent, &child));
        }
        child.online_generation = 10;
        child.scope_hash.push('x');
        assert!(!direct_child(&parent, &child));
        child.scope_hash.pop();
        child.block.number_or_slot = 105;
        assert!(crate::owner_scope::retained_scope_child(&parent, &child, 105));
        assert!(!crate::owner_scope::retained_scope_child(&parent, &child, 104));
        child.scope_hash.push('x');
        assert!(!crate::owner_scope::retained_scope_child(&parent, &child, 105));
        child.scope_hash.pop();
        child.block.parent_hash = "fork".into();
        assert!(!crate::owner_scope::retained_scope_child(&parent, &child, 105));
    }

    #[test]
    fn skipped_slots_require_a_single_hash_link_and_one_publication() {
        let mut parent = crate::owner_baseline::snapshot(1000).reference;
        let mut child = parent.clone();
        child.block.parent_hash = parent.block.hash.clone();
        child.block.hash = "child".into();
        child.journal_seq += 1;
        child.online_generation += 1;
        for slot in [102, 105] {
            child.block.number_or_slot = slot;
            assert!(child_slot(&parent.block, slot));
            assert!(direct_child(&parent, &child));
        }
        for case in [
            "chain", "fork", "same_hash", "missing_hash", "equal", "older", "time",
            "sequence", "generation", "scope", "writer", "canonical",
        ] {
            let mut invalid = child.clone();
            match case {
                "chain" => invalid.block.chain_key.push('x'),
                "fork" => invalid.block.parent_hash.push('x'),
                "same_hash" => invalid.block.hash = parent.block.hash.clone(),
                "missing_hash" => invalid.block.hash.clear(),
                "equal" => invalid.block.number_or_slot = parent.block.number_or_slot,
                "older" => invalid.block.number_or_slot = parent.block.number_or_slot - 1,
                "time" => invalid.block.timestamp_ms -= 1,
                "sequence" => invalid.journal_seq += 1,
                "generation" => invalid.online_generation += 1,
                "scope" => invalid.scope_hash.push('x'),
                "writer" => invalid.writer_epoch += 1,
                "canonical" => invalid.canonical_epoch += 1,
                _ => unreachable!(),
            }
            assert!(!direct_child(&parent, &invalid), "{case}");
        }
        let mut missing = parent.clone();
        missing.block.hash.clear();
        let mut unlinked = child.clone();
        unlinked.block.parent_hash.clear();
        assert!(!direct_child(&missing, &unlinked));

        parent.block.chain_key = "evm:1".into();
        child.block.chain_key = parent.block.chain_key.clone();
        assert!(!child_slot(&parent.block, child.block.number_or_slot));
        assert!(!direct_child(&parent, &child));
        child.block.number_or_slot = parent.block.number_or_slot + 1;
        assert!(direct_child(&parent, &child));
    }

    #[test]
    fn bank_wait_requires_one_bounded_decimal_header() {
        const KEY: &str = "x-xone-wait-bank-ms";
        let mut headers = HeaderMap::new();
        assert_eq!(wait_ms(&headers), None);
        for value in ["", "0", "-1", "+1", "1,2", "101", "1000", "2.5"] {
            headers.insert(KEY, value.parse().unwrap());
            assert_eq!(wait_ms(&headers), None);
        }
        for value in [1, 100] {
            headers.insert(KEY, value.to_string().parse().unwrap());
            assert_eq!(wait_ms(&headers), Some(value));
        }
        headers.append(KEY, "1".parse().unwrap());
        assert_eq!(wait_ms(&headers), None);
    }
}
