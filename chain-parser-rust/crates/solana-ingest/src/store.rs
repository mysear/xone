use rocksdb::{Direction, IteratorMode, Options, WriteBatch, WriteOptions, DB};
use std::path::{Path, PathBuf};
pub(crate) struct OwnerDb(Option<DB>);
impl std::ops::Deref for OwnerDb {
    type Target = DB;
    fn deref(&self) -> &DB {
        self.0
            .as_ref()
            .expect("owner database closed; reopen required")
    }
}
use xone_domain::{err, hash, Gap, HistoryGapArchiveRef, Record, Result, Snapshot, SnapshotRef};
use xone_kafka_transport::{Bootstrap, Cursor, Unit};

#[path = "history_gap_ledger.rs"]
mod history_gap_ledger;
pub use history_gap_ledger::{
    check_import_ready, import_page, seal_archive_page, LedgerImportProgress, LedgerPage,
    LedgerPin, LedgerRecord,
};
pub(crate) use history_gap_ledger::{index_pending, read_page, restored_floor};

#[path = "store_scope_handoff.rs"]
mod scope_handoff;
pub(crate) use scope_handoff::NativeCommitPair;
#[cfg(test)]
#[path = "store_block_tests.rs"]
mod block_tests;
#[cfg(test)]
#[path = "store_scope_handoff_tests.rs"]
mod scope_handoff_tests;
mod storage_metrics;

fn journal_key(sequence: u64) -> String {
    format!("journal/{sequence:020}")
}

pub struct Store {
    pub(crate) history_registration: Option<crate::history_queue::HistoryRegistration>,
    pub(crate) history_uncertain: bool,
    pub(crate) history_retry_at: Option<std::time::Instant>,
    pub(crate) history_retries: u8,
    #[cfg(test)]
    pub(crate) history_fail_write: Option<bool>,
    #[cfg(test)]
    pub(crate) history_save_delay: Option<std::time::Duration>,
    #[cfg(test)]
    pub(crate) history_fail_read: bool,
    pub(crate) db: OwnerDb,
    // The Rust ticker API reads the statistics object shared with this DB via Options.
    statistics: Options,
    path: PathBuf,
    pub(crate) scope_session: u64,
    pub(crate) scope_decode: crate::owner_scope::LedgerDecode,
    pub(crate) uncertain: bool,
    pub(crate) scope_now: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
    owner: String,
    assignment: u64,
    current: Option<Snapshot>,
    previous: Option<SnapshotRef>,
    previous_history_gaps: Vec<Gap>,
    previous_history_gap_archive: Option<HistoryGapArchiveRef>,
    cursor: Option<Cursor>,
    authority_deadline: Option<std::time::Instant>,
}
impl Store {
    pub fn open(path: &Path, owner: &str, assignment: u64) -> Result<Self> {
        let mut options = Options::default();
        options.create_if_missing(true);
        options.enable_statistics();
        options.set_statistics_level(rocksdb::statistics::StatsLevel::ExceptHistogramOrTimers);
        options.set_stats_persist_period_sec(0);
        let db = DB::open(&options, path).map_err(|_| err("ROCKSDB_OPEN"))?;
        let (previous, previous_history_gaps, previous_history_gap_archive) =
            match db.get(b"online/current").map_err(|_| err("ROCKSDB_READ"))? {
                Some(b) => {
                    let snapshot: Snapshot =
                        serde_json::from_slice(&b).map_err(|_| err("ROCKSDB_STATE_CORRUPT"))?;
                    (
                        Some(snapshot.reference),
                        snapshot.history_gaps,
                        snapshot.history_gap_archive,
                    )
                }
                None => (None, Vec::new(), None),
            };
        let cursor = db
            .get(b"online/cursor")
            .map_err(|_| err("ROCKSDB_READ"))?
            .map(|b| serde_json::from_slice(&b).map_err(|_| err("JOURNAL_CURSOR_CORRUPT")))
            .transpose()?;
        let scope_session = db
            .get(b"scope/open-session")
            .map_err(|_| err("ROCKSDB_READ"))?
            .map(|b| serde_json::from_slice::<u64>(&b).map_err(|_| err("SCOPE_LEDGER_CORRUPT")))
            .transpose()?
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| err("SCOPE_SESSION_OVERFLOW"))?;
        let mut sync = WriteOptions::default();
        sync.set_sync(true);
        db.put_opt(
            b"scope/open-session",
            serde_json::to_vec(&scope_session).map_err(|_| err("STATE_ENCODING"))?,
            &sync,
        )
        .map_err(|_| err("ROCKSDB_COMMIT"))?;
        Ok(Self {
            history_registration: None,
            history_uncertain: false,
            history_retry_at: None,
            history_retries: 0,
            #[cfg(test)]
            history_fail_write: None,
            #[cfg(test)]
            history_save_delay: None,
            #[cfg(test)]
            history_fail_read: false,
            scope_session,
            scope_decode: Default::default(),
            uncertain: false,
            scope_now: std::sync::Arc::new(xone_observability::now_ms),
            cursor,
            authority_deadline: None,
            db: OwnerDb(Some(db)),
            statistics: options,
            path: path.to_path_buf(),
            owner: owner.into(),
            assignment,
            current: None,
            previous,
            previous_history_gaps,
            previous_history_gap_archive,
        })
    }
    pub fn current(&self) -> Option<Snapshot> {
        self.current_ref().cloned()
    }
    pub(crate) fn current_ref(&self) -> Option<&Snapshot> {
        if self.uncertain {
            return None;
        }
        if self
            .authority_deadline
            .is_some_and(|d| std::time::Instant::now() >= d)
        {
            None
        } else {
            self.current.as_ref()
        }
    }
    pub fn reopen(&mut self) -> Result<()> {
        let path = self.path.clone();
        let owner = self.owner.clone();
        let assignment = self.assignment;
        let now = self.scope_now.clone();
        let history_registration = self.history_registration.clone();
        let history_uncertain = self.history_uncertain;
        let history_retry_at = self.history_retry_at;
        let history_retries = self.history_retries;
        self.mark_uncertain();
        drop(self.db.0.take());
        let mut opened = Self::open(&path, &owner, assignment)?;
        opened.scope_now = now;
        opened.history_registration = history_registration;
        opened.history_uncertain = history_uncertain;
        opened.history_retry_at = history_retry_at;
        opened.history_retries = history_retries;
        *self = opened;
        Ok(())
    }
    pub(crate) fn check_open_session(&self, expected: u64) -> Result<()> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let raw = self
            .db
            .get(b"scope/open-session")
            .map_err(|_| err("SCOPE_AUTHORITY_READ"))?
            .ok_or_else(|| err("SCOPE_AUTHORITY_MISSING"))?;
        let actual: u64 =
            serde_json::from_slice(&raw).map_err(|_| err("SCOPE_AUTHORITY_CORRUPT"))?;
        if actual != expected || actual != self.scope_session {
            return Err(err("SCOPE_AUTHORITY_CHANGED"));
        }
        Ok(())
    }
    pub fn is_uncertain(&self) -> bool {
        self.uncertain
    }
    pub fn mark_uncertain(&mut self) {
        self.uncertain = true;
        self.suspend();
    }
    pub(crate) fn owner_write(&mut self, batch: WriteBatch) -> Result<()> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let mut options = WriteOptions::default();
        options.set_sync(true);
        if self.db.write_opt(batch, &options).is_err() {
            self.mark_uncertain();
            return Err(err("OWNER_IO_OUTCOME_UNKNOWN"));
        }
        Ok(())
    }
    pub fn persisted_snapshot(&self) -> Result<Option<Snapshot>> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        self.db
            .get(b"online/current")
            .map_err(|_| err("ROCKSDB_READ"))?
            .map(|b| {
                serde_json::from_slice::<Snapshot>(&b).map_err(|_| err("ROCKSDB_STATE_CORRUPT"))
            })
            .transpose()
    }
    pub fn previous(&self) -> Option<SnapshotRef> {
        self.previous.clone()
    }
    pub(crate) fn previous_history_gaps(&self) -> &[Gap] {
        &self.previous_history_gaps
    }

    pub(crate) fn previous_history_gap_archive(&self) -> Option<&HistoryGapArchiveRef> {
        self.previous_history_gap_archive.as_ref()
    }

    pub(crate) fn check_history_gap_archive(
        &self,
        reference: &SnapshotRef,
        archive: &HistoryGapArchiveRef,
    ) -> Result<()> {
        history_gap_ledger::require_archive(self, reference, Some(archive)).map(|_| ())
    }

    pub(crate) fn remember_committed_history_gap_archive(
        &mut self,
        reference: &SnapshotRef,
        cursor: &Cursor,
        archive: &HistoryGapArchiveRef,
    ) -> Result<()> {
        history_gap_ledger::remember_committed_archive(self, reference, cursor, archive)
    }

    pub(crate) fn import_waiting_history_gap_page(
        &mut self,
        expected_chain: &str,
        pin: &LedgerPin,
        records: &[LedgerRecord],
    ) -> Result<LedgerImportProgress> {
        history_gap_ledger::import_waiting_archive_page(self, expected_chain, pin, records)
    }

    pub(crate) fn compact_history_gaps(
        &self,
        snapshot: &mut Snapshot,
        floor: Option<&SnapshotRef>,
        prospective_canonical_epoch: u64,
    ) -> Result<()> {
        history_gap_ledger::compact(self, snapshot, floor, prospective_canonical_epoch)
    }
    pub fn set_authority_deadline(&mut self, deadline: std::time::Instant) {
        self.authority_deadline = Some(deadline);
    }
    pub fn suspend(&mut self) {
        self.current = None;
    }
    pub fn publish_baseline(&mut self, s: Snapshot) -> Result<()> {
        self.apply(s, None, "ONLINE_BASELINE_COMMIT")
    }
    /// Apply a same-generation tail unit after its predecessor has already
    /// been committed locally. BLOCK_COMMIT never allocates a new generation
    /// and therefore has a stricter predecessor check than a baseline.
    pub fn publish_block(&mut self, s: Snapshot, cursor: Cursor) -> Result<()> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        Self::validate_cursor(&cursor)?;
        self.apply(s, Some(cursor), "BLOCK_COMMIT")
    }
    fn validate_cursor(cursor: &Cursor) -> Result<()> {
        if cursor.partition != 0 || cursor.offset < 1 || cursor.topic.is_empty() {
            return Err(err("JOURNAL_CURSOR_INVALID"));
        }
        Ok(())
    }
    fn apply(&mut self, s: Snapshot, cursor: Option<Cursor>, kind: &str) -> Result<()> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        self.validate_unit(&s, kind)?;
        let record = Record {
            reference: s.reference.clone(),
            kind: kind.into(),
            normalized_facts: None,
            record_id: format!(
                "{}/{}/{}",
                s.reference.block.chain_key, s.reference.online_generation, s.reference.journal_seq
            ),
            payload_hash: hash(&s.pools)?,
            pools: s.pools.clone(),
        };
        let mut batch = WriteBatch::default();
        batch.put(
            b"online/current",
            serde_json::to_vec(&s).map_err(|_| err("STATE_ENCODING"))?,
        );
        batch.put(
            journal_key(s.reference.journal_seq),
            serde_json::to_vec(&record).map_err(|_| err("STATE_ENCODING"))?,
        );
        if let Some(c) = &cursor {
            batch.put(
                b"online/cursor",
                serde_json::to_vec(c).map_err(|_| err("STATE_ENCODING"))?,
            );
            batch.delete(b"online/prepared");
        }
        crate::owner_scope::apply_scope_batch(self, &s, cursor.as_ref(), kind, &mut batch)?;
        scope_handoff::stage(self, &s, kind, &mut batch)?;
        scope_handoff::stage_native_bank_pair(self, &s, kind, cursor.is_some(), &mut batch)?;
        history_gap_ledger::stage(self, &s, kind, cursor.as_ref(), &mut batch)?;
        crate::history_queue::stage_snapshot(self, &s, kind, &mut batch);
        self.owner_write(batch)?;
        if cursor.is_some() {
            self.cursor = cursor;
        }
        self.previous = Some(s.reference.clone());
        self.previous_history_gaps.clone_from(&s.history_gaps);
        self.previous_history_gap_archive
            .clone_from(&s.history_gap_archive);
        let scope_live = match crate::owner_scope::after_apply(self, &s, kind) {
            Ok(live) => live,
            Err(error) => {
                self.current = None;
                return Err(error);
            }
        };
        self.current = if kind == "ONLINE_SCOPE_REVOKED" || !scope_live {
            None
        } else {
            Some(s)
        };
        Ok(())
    }
    pub(crate) fn validate_unit(&self, s: &Snapshot, kind: &str) -> Result<()> {
        s.validate(&self.owner, self.assignment)?;
        check_import_ready(self, &s.reference.block.chain_key)?;
        if kind != "BLOCK_COMMIT" {
            history_gap_ledger::require_archive(
                self,
                &s.reference,
                s.history_gap_archive.as_ref(),
            )?;
        }
        if kind == "ONLINE_SCOPE_REVOKED" {
            let old: Snapshot = serde_json::from_slice(
                &self
                    .db
                    .get(b"online/current")
                    .map_err(|_| err("ROCKSDB_READ"))?
                    .ok_or_else(|| err("BASELINE_REQUIRED"))?,
            )
            .map_err(|_| err("ROCKSDB_STATE_CORRUPT"))?;
            let mut expected = old.clone();
            expected.reference.journal_seq = expected
                .reference
                .journal_seq
                .checked_add(1)
                .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
            if s != &expected {
                return Err(err("REVOCATION_SCOPE_MISMATCH"));
            }
            return Ok(());
        }
        if kind == "BLOCK_COMMIT" {
            let previous = self
                .persisted_snapshot()?
                .ok_or_else(|| err("BLOCK_PREDECESSOR_REQUIRED"))?;
            let old = &previous.reference;
            let next = &s.reference;
            let predecessor_record = self
                .db
                .get(journal_key(old.journal_seq))
                .map_err(|_| err("ROCKSDB_READ"))?
                .ok_or_else(|| err("BLOCK_PREDECESSOR_RECORD_MISSING"))
                .and_then(|bytes| {
                    serde_json::from_slice::<Record>(&bytes)
                        .map_err(|_| err("BLOCK_PREDECESSOR_RECORD_CORRUPT"))
                })?;
            if predecessor_record.reference != previous.reference {
                return Err(err("BLOCK_PREDECESSOR_MISMATCH"));
            }
            if !matches!(
                predecessor_record.kind.as_str(),
                "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT"
            ) {
                return Err(err("BLOCK_PREDECESSOR_KIND"));
            }
            if next.block.chain_key != old.block.chain_key {
                return Err(err("BLOCK_CHAIN_MISMATCH"));
            }
            if next.online_generation != old.online_generation {
                return Err(err("BLOCK_GENERATION_MISMATCH"));
            }
            if next.writer_epoch != old.writer_epoch {
                return Err(err("BLOCK_WRITER_EPOCH_MISMATCH"));
            }
            if next.canonical_epoch != old.canonical_epoch {
                return Err(err("BLOCK_CANONICAL_EPOCH_MISMATCH"));
            }
            if next.scope_hash != old.scope_hash {
                return Err(err("BLOCK_SCOPE_MISMATCH"));
            }
            if next.adapter_set_hash != old.adapter_set_hash {
                return Err(err("BLOCK_ADAPTER_MISMATCH"));
            }
            if next.owner_service != old.owner_service {
                return Err(err("BLOCK_OWNER_MISMATCH"));
            }
            if next.owner_assignment_version != old.owner_assignment_version {
                return Err(err("BLOCK_ASSIGNMENT_MISMATCH"));
            }
            if next.schema_version != old.schema_version {
                return Err(err("BLOCK_SCHEMA_MISMATCH"));
            }
            let expected_sequence = old
                .journal_seq
                .checked_add(1)
                .ok_or_else(|| err("BLOCK_SEQUENCE_OVERFLOW"))?;
            if next.journal_seq != expected_sequence {
                return Err(err("BLOCK_SEQUENCE_GAP"));
            }
            if next.block.parent_hash != old.block.hash {
                return Err(err("BLOCK_PARENT_MISMATCH"));
            }
            if next.block.number_or_slot <= old.block.number_or_slot {
                return Err(err("BLOCK_SLOT_NOT_INCREASING"));
            }
            if s.source == previous.source {
                return Err(err("BLOCK_SOURCE_NOT_NEW"));
            }
            if s.history_gaps != previous.history_gaps {
                return Err(err("BLOCK_HISTORY_GAPS_MISMATCH"));
            }
            if s.history_gap_archive != previous.history_gap_archive {
                return Err(err("BLOCK_HISTORY_ARCHIVE_MISMATCH"));
            }
            history_gap_ledger::require_archive(
                self,
                &s.reference,
                s.history_gap_archive.as_ref(),
            )?;
            return Ok(());
        }
        if kind != "ONLINE_BASELINE_COMMIT" {
            return Err(err("PREPARED_KIND_UNSUPPORTED"));
        }
        if let Some(p) = &self.previous {
            if s.reference.online_generation <= p.online_generation
                || s.reference.writer_epoch < p.writer_epoch
                || s.reference.canonical_epoch < p.canonical_epoch
                || s.reference.journal_seq <= p.journal_seq
            {
                return Err(err("STALE_BASELINE"));
            }
        }
        Ok(())
    }
    pub fn revoke_local(&mut self, old: Snapshot) -> Result<()> {
        let mut revoked = old;
        revoked.reference.journal_seq = revoked
            .reference
            .journal_seq
            .checked_add(1)
            .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
        self.apply(revoked, None, "ONLINE_SCOPE_REVOKED")
    }
    pub fn prepare(&mut self, u: &Unit) -> Result<()> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        if u.kind == "BLOCK_COMMIT" && u.normalized_facts.is_some() {
            return Err(err("BLOCK_NORMALIZED_FACTS_UNSUPPORTED"));
        }
        self.validate_unit(&u.snapshot, &u.kind)?;
        let bytes = serde_json::to_vec(u).map_err(|_| err("STATE_ENCODING"))?;
        if let Some(old) = self
            .db
            .get(b"online/prepared")
            .map_err(|_| err("ROCKSDB_READ"))?
        {
            if old != bytes {
                return Err(err("PREPARED_CONFLICT"));
            }
            return Ok(());
        }
        let mut batch = WriteBatch::default();
        batch.put(b"online/prepared", bytes);
        self.owner_write(batch)?;
        if u.kind == "ONLINE_SCOPE_REVOKED" {
            self.suspend();
        }
        Ok(())
    }
    pub fn prepared(&self) -> Result<Option<Unit>> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        self.db
            .get(b"online/prepared")
            .map_err(|_| err("ROCKSDB_READ"))?
            .map(|b| serde_json::from_slice(&b).map_err(|_| err("PREPARED_CORRUPT")))
            .transpose()
    }
    pub fn discard_prepared(&mut self) -> Result<()> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        crate::owner_scope::discard_scope_intent(self)?;
        if self
            .db
            .get(b"online/prepared")
            .map_err(|_| err("ROCKSDB_READ"))?
            .is_none()
        {
            return Ok(());
        }
        let mut batch = WriteBatch::default();
        batch.delete(b"online/prepared");
        self.owner_write(batch)
    }
    pub fn apply_prepared(&mut self, cursor: Cursor) -> Result<()> {
        let u = self.prepared()?.ok_or_else(|| err("PREPARED_REQUIRED"))?;
        Self::validate_cursor(&cursor)?;
        if u.kind == "BLOCK_COMMIT" && u.normalized_facts.is_some() {
            return Err(err("BLOCK_NORMALIZED_FACTS_UNSUPPORTED"));
        }
        self.apply(u.snapshot, Some(cursor), &u.kind)
    }
    pub fn bootstrap_head(&self) -> Result<(SnapshotRef, Cursor)> {
        if self.uncertain
            || self
                .authority_deadline
                .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(err("CHAIN_NOT_READY"));
        }
        let reference = self
            .current
            .as_ref()
            .ok_or_else(|| err("CHAIN_NOT_READY"))?
            .reference
            .clone();
        let cursor = self
            .cursor
            .clone()
            .ok_or_else(|| err("BOOTSTRAP_NOT_READY"))?;
        Ok((reference, cursor))
    }
    pub fn bootstrap(&self) -> Result<Bootstrap> {
        Ok(Bootstrap {
            snapshot: self.current().ok_or_else(|| err("CHAIN_NOT_READY"))?,
            cursor: self
                .cursor
                .clone()
                .ok_or_else(|| err("BOOTSTRAP_NOT_READY"))?,
        })
    }
    pub fn journal(&self, after: u64, limit: usize) -> Result<Vec<Record>> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        if limit == 0 || limit > 1000 {
            return Err(err("JOURNAL_LIMIT"));
        }
        let key = journal_key(after.saturating_add(1));
        let mut out = Vec::new();
        for item in self
            .db
            .iterator(IteratorMode::From(key.as_bytes(), Direction::Forward))
        {
            let (k, v) = item.map_err(|_| err("ROCKSDB_READ"))?;
            if !k.starts_with(b"journal/") || out.len() >= limit {
                break;
            }
            out.push(serde_json::from_slice(&v).map_err(|_| err("JOURNAL_CORRUPT"))?);
        }
        Ok(out)
    }
    pub fn history(&self, s: &Snapshot) -> Result<()> {
        self.db
            .put(
                format!("history/{}", s.reference.block.hash),
                serde_json::to_vec(s).map_err(|_| err("STATE_ENCODING"))?,
            )
            .map_err(|_| err("ROCKSDB_HISTORY_WRITE"))
    }
}
