//! A suspended Router can wait for the one complete Bank already being
//! published. The notification alone never authorizes a read.
use super::*;
use tokio::time::Instant;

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

fn direct_child(parent: &SnapshotRef, next: &SnapshotRef) -> bool {
    next.block.extends(&parent.block)
        && next.block.hash != parent.block.hash
        && parent.journal_seq.checked_add(1) == Some(next.journal_seq)
        && parent.online_generation.checked_add(1) == Some(next.online_generation)
        && next.writer_epoch == parent.writer_epoch
        && next.canonical_epoch == parent.canonical_epoch
        && next.owner_assignment_version == parent.owner_assignment_version
        && next.owner_service == parent.owner_service
        && next.scope_hash == parent.scope_hash
        && next.adapter_set_hash == parent.adapter_set_hash
        && next.schema_version == parent.schema_version
}

impl Parser {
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
                    let snapshot = self.read_after_bank(key, headers, Some(&start), stage).await?;
                    let live = self.stream_status(key)?;
                    if !live.finished_bank(&start)
                        || Some(snapshot.reference.block.number_or_slot) != start.complete_bank_slot
                        || *signal.borrow() != epoch
                        || *self.stream_stop.borrow()
                    {
                        return Err(err("CHAIN_NOT_READY"));
                    }
                    Some((signal, epoch, live, Some(snapshot.reference)))
                } else {
                    (start.phase == "LIVE" && start.session_committed && start.last_error.is_empty())
                        .then_some((signal, epoch, start, None))
                }
            }
            None => None,
        };
        let Some((signal, epoch, start, waited)) = guard else {
            let before = self.read_after_bank(key, headers, None, stage).await?.reference;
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
        let (before, advanced) = if let Some(reference) = waited {
            // Already consumed the one permitted publication. Reuse only
            // the verified interior and check the fresh boundaries below.
            (reference, true)
        } else {
            self.initial_live_reference(key, headers, &start, epoch, stage).await?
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
        let after = if advanced {
            // The first read already crossed the permitted publication.
            self.checked_current(key).await?
        } else {
            self.read_after_bank(key, headers, None, stage).await?
        }.reference;
        check_session(&after)?;
        if before == after {
            save(&before, path)?;
            return Ok((before, head));
        }
        if advanced || !direct_child(&before, &after) {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        // Re-read the confirmed head against the actual child. A skipped
        // height cannot establish continuity from only these two headers.
        *stage = "second_rpc";
        let (fresh, path) = self.rpc.quote_head_path(
            chain, &after.block, max_age, deadline, Some(&path),
        ).await?;
        *stage = "final_check";
        if (fresh != head && (!fresh.extends(&head) || fresh.hash == head.hash))
            || self.checked_current(key).await?.reference != after
        {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        check_session(&after)?;
        save(&after, path)?;
        Ok((after, fresh))
    }

    async fn initial_live_reference(
        &self,
        key: &str,
        headers: &HeaderMap,
        start: &StreamStatus,
        epoch: u64,
        stage: &mut &'static str,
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
                    || pending.complete_bank_slot != parent.block.number_or_slot.checked_add(1)
                    || *self.bank_signals[key].borrow() != epoch
                    || *self.stream_stop.borrow()
                {
                    return Err(error);
                }
                *stage = "first_wait";
                (self.read_after_bank(key, headers, Some(&pending), stage).await?.reference, true)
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
        self.read_after_bank(key, headers, None, &mut stage).await
    }

    async fn read_after_bank(
        &self,
        key: &str,
        headers: &HeaderMap,
        expected: Option<&StreamStatus>,
        stage: &mut &'static str,
    ) -> Result<Snapshot> {
        let Some((ms, signal)) = wait_ms(headers).zip(self.bank_signals.get(key))
            .filter(|_| self.source.is_none() && self.config.config.service.mode == "rpc")
        else {
            return self.checked_current(key).await;
        };
        let deadline = Instant::now()
            + Duration::from_millis(ms.min(self.config.config.journal.request_timeout_ms));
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
                        || target.complete_bank_slot != reference.block.number_or_slot.checked_add(1)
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
                return self.checked_current(key).await;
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
            _ = tokio::time::sleep_until(deadline) => return Err(err("CHAIN_NOT_READY")),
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
