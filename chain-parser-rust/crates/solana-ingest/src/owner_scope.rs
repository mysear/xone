//! R04 ledger in the EXISTING owner RocksDB. Scope ready, snapshot, journal and
//! commit proof share the owner apply WriteBatch. No file store participates.
use crate::{
    scope::{scope_store::*, *},
    service::scope_transition::ScopeTransitionProof,
    store::Store,
};
use rocksdb::WriteBatch;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
};
use xone_domain::{err, hash, BlockRef, Snapshot, SnapshotRef};
use xone_kafka_transport::{Cursor, Unit};
const KEY: &[u8] = b"scope/ledger-v1";
pub type CheckAuthority = Arc<dyn Fn(&Fence) -> ScopeResult<()> + Send + Sync>;
pub type PublishBridge =
    Arc<dyn Fn(&Cancellation, &ScopeJob, Publication) -> ScopeResult<()> + Send + Sync>;
type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    job: ScopeJob,
    session: u64,
    deadline: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    job_id: String,
    attempt: u64,
    session: u64,
    unit_hash: String,
    publication: Publication,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    proof: OnlineScopeCommit,
    attempt: u64,
    session: u64,
    unit_hash: String,
    reference: SnapshotRef,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    version: u32,
    max_bytes: u64,
    session: u64,
    fence: Fence,
    until: u64,
    jobs: BTreeMap<String, Entry>,
    data: BTreeMap<String, Publication>,
    commits: BTreeMap<String, Commit>,
    intent: Option<Intent>,
    #[serde(default)]
    demands: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    manifests: BTreeMap<String, NativeManifestRef>,
}
impl Ledger {
    fn job_needs_native_input(&self, entry: &Entry) -> bool {
        // Terminal audit rows cannot resume recovery. Current and prepared
        // snapshots retain their own inputs, and unresolved intents retain theirs.
        !entry.job.phase.terminal()
            || self
                .intent
                .as_ref()
                .is_some_and(|intent| intent.job_id == entry.job.id)
    }

    fn record_native_manifest(&mut self, snapshot: &Snapshot) -> ScopeResult<()> {
        let Ok(source) = serde_json::from_str::<crate::service::StreamEvidence>(&snapshot.source)
        else {
            return Ok(());
        };
        let block = &snapshot.reference.block;
        let filename = format!(
            "{}-{}-{}.json",
            source.session_id, block.number_or_slot, source.bank_id
        );
        let pool_ids: Vec<_> = snapshot.pools.iter().map(|pool| pool.pool_id.clone()).collect();
        let load_pool_ids = if source.manifest_pool_ids == pool_ids {
            Vec::new()
        } else {
            source.manifest_pool_ids
        };
        // The anchor can be an intermediate Bank earlier than the first live
        // publication. Retain the certificate on its exact native reference.
        let mut transition = source
            .scope_transition
            .filter(|proof| proof.previous_native.is_some());
        let references = source
            .intermediate_manifests
            .into_iter()
            .chain(std::iter::once(NativeManifestRef {
                filename,
                blockhash: block.hash.clone(),
                sha256: source.manifest_sha256,
                bytes: source.manifest_bytes,
                load_pool_ids,
                catalog_identity: source.catalog_identity,
                pool_ids,
                scope_transition: None,
            }));
        for mut reference in references {
            if reference.scope_transition.is_some() {
                return Err(ScopeError::StoreConflict);
            }
            if transition.as_ref().is_some_and(|proof| {
                proof.matches_first_manifest(&reference.filename, &reference.blockhash, &reference.sha256)
            }) {
                reference.scope_transition = transition.take();
            }
            if let Some(existing) = self.manifests.get(&reference.filename) {
                if existing.sha256 != reference.sha256
                    || existing.blockhash != reference.blockhash
                    || reference.scope_transition.as_ref().is_some_and(|proof| {
                        existing.scope_transition.as_ref() != Some(proof)
                    })
                {
                    return Err(ScopeError::StoreConflict);
                }
                // Replay starts with the original scope even if a later publication reuses the Bank.
                continue;
            }
            self.manifests.insert(reference.filename.clone(), reference);
        }
        if transition.is_some() {
            return Err(ScopeError::StoreConflict);
        }
        Ok(())
    }
}
fn io(e: xone_domain::Error) -> ScopeError {
    ScopeError::Storage(e.0)
}
fn db_lock(db: &Mutex<Store>) -> ScopeResult<MutexGuard<'_, Store>> {
    db.lock().map_err(|_| ScopeError::StoreClosed)
}
// The scope controller repeatedly reads the same ledger between durable
// transitions. Cache one bounded decode per open store, never a readiness
// verdict. Every read still requires the exact current RocksDB bytes.
#[derive(Default)]
pub(crate) struct LedgerDecode(Mutex<Option<(Vec<u8>, Arc<Ledger>)>>);
const MAX_DECODE_INPUT_BYTES: usize = 1024 * 1024;

fn load(db: &Store) -> ScopeResult<Option<Arc<Ledger>>> {
    read_ledger(db, true)
}

// A writer takes the matching decode out of the cache before any edits.
// Existing readers keep their immutable copy. If the write aborts, the
// next read decodes the unchanged durable state again.
fn load_for_update(db: &Store) -> ScopeResult<Option<Ledger>> {
    Ok(read_ledger(db, false)?.map(Arc::unwrap_or_clone))
}

fn read_ledger(db: &Store, cache_read: bool) -> ScopeResult<Option<Arc<Ledger>>> {
    if db.uncertain {
        return Err(ScopeError::StoreClosed);
    }
    let raw = db.db.get_pinned(KEY).map_err(|_| ScopeError::StoreCorrupt)?;
    let mut cached = db.scope_decode.0.lock().map_err(|_| ScopeError::StoreClosed)?;
    let Some(raw) = raw else {
        *cached = None;
        return Ok(None);
    };
    if let Some((bytes, ledger)) = cached.take() {
        if bytes.as_slice() == &*raw {
            if cache_read {
                *cached = Some((bytes, ledger.clone()));
            }
            return Ok(Some(ledger));
        }
    }
    let ledger: Ledger = serde_json::from_slice(&raw).map_err(|_| ScopeError::StoreCorrupt)?;
    validate_ledger(&ledger)?;
    let ledger = Arc::new(ledger);
    if cache_read && raw.len() <= MAX_DECODE_INPUT_BYTES {
        *cached = Some((raw.to_vec(), ledger.clone()));
    }
    Ok(Some(ledger))
}

fn validate_ledger(ledger: &Ledger) -> ScopeResult<()> {
    if ledger.version != 1
        || !crate::scope::valid_fence(&ledger.fence)
        || ledger.jobs.iter().any(|(id, e)| *id != e.job.id || !valid_job_shape(&e.job))
    {
        return Err(ScopeError::StoreCorrupt);
    }
    Ok(())
}

// Only the final, trimmed ledger and the exact bytes written in the synced
// batch may be retained. The next reader still checks the pinned DB value.
fn remember_written(db: &mut Store, ledger: Ledger, bytes: Vec<u8>) -> ScopeResult<()> {
    let cached = db.scope_decode.0.get_mut().map_err(|_| ScopeError::StoreClosed)?;
    *cached = None;
    if db.uncertain {
        return Err(ScopeError::StoreClosed);
    }
    if bytes.len() <= MAX_DECODE_INPUT_BYTES {
        *cached = Some((bytes, Arc::new(ledger)));
    }
    Ok(())
}
fn encoded(l: &Ledger, max: u64) -> ScopeResult<Vec<u8>> {
    let b = serde_json::to_vec(l).map_err(|_| ScopeError::StoreCorrupt)?;
    if b.len() as u64 > max {
        return Err(ScopeError::Budget);
    }
    Ok(b)
}
// Charge future Publication bytes before admitting work. Four encoded bytes
// per input byte cover both base64 and the legacy JSON arrays.
// Exact prepared/committed shapes are checked again with the actual owner Unit.
fn reserved_ledger_bytes(l: &Ledger, mut total: u64) -> ScopeResult<u64> {
    for (id, entry) in &l.jobs {
        let j = &entry.job;
        if j.phase.terminal() || l.intent.as_ref().is_some_and(|i| i.job_id == *id) {
            continue;
        }
        let mut future = entry.clone();
        future.job.phase = ScopePhase::TailAligning;
        future.job.attempt = u64::MAX;
        future.deadline = u64::MAX;
        future.job.cursor = j.anchor.cursor;
        future.job.restored_accounts = j.dependencies.len() as u64;
        if future.job.baseline_hash.is_empty() {
            future.job.baseline_hash = "0".repeat(64);
        }
        if future.job.buffer_id.is_empty() {
            future.job.buffer_id = "0".repeat(128);
        }
        if future.job.history_gap.is_none() {
            future.job.history_gap = Some(HistoryGap {
                after: u64::MAX,
                through: u64::MAX,
                reason: "HEAD_FIRST_BASELINE".into(),
            });
        }
        let publication = Publication {
            fence: j.fence.clone(),
            anchor: j.anchor.clone(),
            pool_ids: j.pool_ids.clone(),
            dependencies: j.dependencies.clone(),
            accounts: j
                .dependencies
                .iter()
                .map(|d| ScopeAccount {
                    id: d.id.clone(),
                    data: vec![],
                    anchor: j.anchor.clone(),
                })
                .collect(),
            baseline_hash: future.job.baseline_hash.clone(),
            buffer_id: future.job.buffer_id.clone(),
            cursor: j.anchor.cursor,
            history_gap: future.job.history_gap.clone(),
        };
        let reference = SnapshotRef {
            block: xone_domain::BlockRef {
                chain_key: j.fence.chain_key.clone(),
                number_or_slot: j.anchor.height,
                hash: j.anchor.hash.clone(),
                parent_hash: "0".repeat(j.anchor.hash.len().max(64)),
                timestamp_ms: j.anchor.timestamp_ms,
            },
            canonical_epoch: j.fence.canonical_epoch,
            journal_seq: u64::MAX,
            schema_version: u32::MAX,
            adapter_set_hash: j.fence.adapter_version.clone(),
            online_generation: j.fence.generation,
            scope_hash: "0".repeat(64),
            writer_epoch: j.fence.writer_epoch,
            owner_service: j.fence.owner.clone(),
            owner_assignment_version: j.fence.assignment,
        };
        let commit = Commit {
            proof: OnlineScopeCommit {
                job_id: id.clone(),
                fence: j.fence.clone(),
                cursor: j.anchor.cursor,
                commit_id: "0".repeat(64),
            },
            attempt: u64::MAX,
            session: entry.session,
            unit_hash: "0".repeat(64),
            reference,
        };
        let intent = Intent {
            job_id: id.clone(),
            attempt: u64::MAX,
            session: entry.session,
            unit_hash: "0".repeat(64),
            publication: publication.clone(),
        };
        let bytes = |v| {
            serde_json::to_vec(v)
                .map(|b| b.len() as u64)
                .map_err(|_| ScopeError::StoreCorrupt)
        };
        let publication_bytes = serde_json::to_vec(&publication)
            .map_err(|_| ScopeError::StoreCorrupt)?
            .len() as u64;
        let intent_bytes = serde_json::to_vec(&intent)
            .map_err(|_| ScopeError::StoreCorrupt)?
            .len() as u64;
        let commit_bytes = serde_json::to_vec(&commit)
            .map_err(|_| ScopeError::StoreCorrupt)?
            .len() as u64;
        let growth = bytes(&future)?.saturating_sub(bytes(entry)?);
        let extra = intent_bytes
            .max(
                publication_bytes
                    .checked_add(commit_bytes)
                    .ok_or(ScopeError::Budget)?,
            )
            .checked_add(j.reserved_bytes.checked_mul(4).ok_or(ScopeError::Budget)?)
            .ok_or(ScopeError::Budget)?
            .checked_add(growth)
            .and_then(|n| n.checked_add((id.len() as u64).saturating_mul(2) + 32))
            .ok_or(ScopeError::Budget)?;
        total = total.checked_add(extra).ok_or(ScopeError::Budget)?;
    }
    Ok(total)
}

// Retire only audit records with no current/prepared/active/intent authority.
// The caller persists deletions together with its new ledger/owner transaction.
fn trim_ledger(
    db: &Store,
    l: &mut Ledger,
    limits: &FileScopeLimits,
    prepared: Option<&Unit>,
    prepared_ref: Option<&SnapshotRef>,
) -> ScopeResult<Vec<u8>> {
    let current = db.persisted_snapshot().map_err(io)?.map(|s| s.reference);
    let protected = l
        .jobs
        .iter()
        .filter(|(id, e)| {
            !e.job.phase.terminal()
                || l.intent.as_ref().is_some_and(|i| i.job_id == **id)
                || l.commits.get(*id).is_some_and(|c| {
                    current.as_ref() == Some(&c.reference) || prepared_ref == Some(&c.reference)
                })
        })
        .map(|(id, _)| id.clone())
        .collect::<std::collections::BTreeSet<_>>();
    loop {
        if l.jobs.len() as u64 <= limits.max_retained_jobs {
            let bytes = serde_json::to_vec(l).map_err(|_| ScopeError::StoreCorrupt)?;
            let fits = reserved_ledger_bytes(l, bytes.len() as u64)? <= limits.max_snapshot_bytes
                && match prepared {
                    Some(u) if l.intent.is_some() => {
                        let committed = committed_projection(l, u)?;
                        let bytes =
                            serde_json::to_vec(&committed).map_err(|_| ScopeError::StoreCorrupt)?;
                        reserved_ledger_bytes(&committed, bytes.len() as u64)?
                            <= limits.max_snapshot_bytes
                    }
                    _ => true,
                };
            if fits {
                return Ok(bytes);
            }
        }
        let retired = l
            .jobs
            .iter()
            .filter(|(id, e)| e.job.phase.terminal() && !protected.contains(*id))
            .min_by_key(|(_, e)| (e.job.fence.generation, e.job.anchor.cursor))
            .map(|(id, _)| id.clone())
            .ok_or(ScopeError::Budget)?;
        l.jobs.remove(&retired);
        l.data.remove(&retired);
        l.commits.remove(&retired);
    }
}

fn active(db: &Store, l: &Ledger, f: &Fence, now: u64) -> ScopeResult<()> {
    if db.uncertain {
        return Err(ScopeError::StoreClosed);
    }
    if l.session != db.scope_session || l.fence != *f || now >= l.until {
        return Err(ScopeError::FenceChanged);
    }
    Ok(())
}

fn retained_fence_matches(reference: &SnapshotRef, actual: &Fence, chain_identity: &str) -> bool {
    actual.chain_key == reference.block.chain_key
        && actual.chain_identity == chain_identity
        && actual.owner == reference.owner_service
        && actual.assignment == reference.owner_assignment_version
        && (actual.generation == reference.online_generation
            || reference
                .online_generation
                .checked_add(1)
                .is_some_and(|generation| actual.generation == generation))
        && actual.canonical_epoch == reference.canonical_epoch
        && actual.writer_epoch == reference.writer_epoch
        && actual.adapter_version == reference.adapter_set_hash
        && actual.schema_version == reference.schema_version.to_string()
}

// A pending slot can bind a wait, but cannot establish ancestry on its own.
pub(crate) fn child_slot(parent: &BlockRef, slot: u64) -> bool {
    slot > parent.number_or_slot
        && (parent.chain_key.starts_with("solana:") || parent.number_or_slot.checked_add(1) == Some(slot))
}

pub(crate) fn direct_block_child(parent: &BlockRef, next: &BlockRef) -> bool {
    if !parent.chain_key.starts_with("solana:") {
        return next.extends(parent) && next.hash != parent.hash;
    }
    next.chain_key == parent.chain_key
        && next.number_or_slot > parent.number_or_slot
        && !parent.hash.is_empty()
        && !next.hash.is_empty()
        && next.hash != parent.hash
        && next.parent_hash == parent.hash
        && next.timestamp_ms >= parent.timestamp_ms
}

pub(crate) fn direct_child(parent: &SnapshotRef, next: &SnapshotRef) -> bool {
    direct_block_child(&parent.block, &next.block)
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

pub(crate) fn retained_scope_child(parent: &SnapshotRef, next: &SnapshotRef, target_slot: u64) -> bool {
    next.block.number_or_slot == target_slot && direct_child(parent, next)
}

fn retained_attempt_phase_is_active(phase: ScopePhase) -> bool {
    matches!(
        phase,
        ScopePhase::Admitted
            | ScopePhase::LiveBuffering
            | ScopePhase::BaselineAcquiring
            | ScopePhase::Restoring
            | ScopePhase::TailAligning
    )
}

fn attempt<'a>(db: &Store, l: &'a Ledger, j: &ScopeJob, now: u64) -> ScopeResult<&'a Entry> {
    active(db, l, &j.fence, now)?;
    let e = l.jobs.get(&j.id).ok_or(ScopeError::StoreConflict)?;
    if e.session != db.scope_session
        || e.job.attempt != j.attempt
        || j.attempt == 0
        || now >= e.deadline
        || !immutable_job(&e.job, j)
        || e.job.phase.terminal()
    {
        return Err(ScopeError::StoreConflict);
    }
    Ok(e)
}
fn capacity(l: &Ledger, except: &str, j: &ScopeJob, limits: &ScopeLimits) -> ScopeResult<()> {
    let mut jobs = 1u64;
    let mut bytes = j.reserved_bytes;
    for (id, e) in &l.jobs {
        if id != except && !e.job.phase.terminal() {
            jobs = jobs.checked_add(1).ok_or(ScopeError::Budget)?;
            bytes = bytes
                .checked_add(e.job.reserved_bytes)
                .ok_or(ScopeError::Budget)?;
        }
    }
    if jobs > limits.max_jobs || bytes > limits.max_account_bytes {
        return Err(ScopeError::Budget);
    }
    Ok(())
}
#[derive(Clone)]
pub struct OwnerScopeStore {
    db: Arc<Mutex<Store>>,
    limits: FileScopeLimits,
    now: Clock,
    check: CheckAuthority,
    bridge: Option<PublishBridge>,
}
impl OwnerScopeStore {
    pub fn new(
        db: Arc<Mutex<Store>>,
        limits: FileScopeLimits,
        now: Clock,
        check: CheckAuthority,
        bridge: Option<PublishBridge>,
    ) -> ScopeResult<Self> {
        if limits.max_jobs == 0
            || limits.max_retained_jobs < limits.max_jobs
            || limits.max_snapshot_bytes == 0
            || limits.attempt_lease_ms == 0
            || limits.max_authority_lease_ms == 0
        {
            return Err(ScopeError::Data);
        }
        db_lock(&db)?.scope_now = now.clone();
        Ok(Self {
            db,
            limits,
            now,
            check,
            bridge,
        })
    }
    pub fn begin(&self, fence: Fence, until: u64) -> ScopeResult<()> {
        (self.check)(&fence)?;
        let now = (self.now)();
        if !crate::scope::valid_fence(&fence)
            || until <= now
            || until - now > self.limits.max_authority_lease_ms
        {
            return Err(ScopeError::Data);
        }
        let mut db = db_lock(&self.db)?;
        if db.prepared().map_err(io)?.is_some() {
            return Err(ScopeError::Storage(
                "OWNER_PREPARED_RECONCILE_REQUIRED".into(),
            ));
        }
        let l = match load_for_update(&db)? {
            Some(mut old) => {
                if old.intent.is_some()
                    || !fence_advance(&old.fence, &fence)
                    || (old.session != db.scope_session && fence.generation <= old.fence.generation)
                {
                    return Err(ScopeError::FenceChanged);
                }
                for e in old.jobs.values_mut() {
                    if (e.job.fence != fence || e.session != db.scope_session)
                        && !e.job.phase.terminal()
                    {
                        e.job.phase = ScopePhase::Failed;
                        e.job.failure = "OWNER_FENCE_CHANGED".into();
                        e.deadline = 0;
                    }
                }
                old.max_bytes = self.limits.max_snapshot_bytes;
                old.session = db.scope_session;
                old.fence = fence.clone();
                old.until = until;
                old
            }
            None => Ledger {
                version: 1,
                max_bytes: self.limits.max_snapshot_bytes,
                session: db.scope_session,
                fence: fence.clone(),
                until,
                jobs: BTreeMap::new(),
                data: BTreeMap::new(),
                commits: BTreeMap::new(),
                intent: None,
                demands: BTreeMap::new(),
                manifests: BTreeMap::new(),
            },
        };
        self.write(&mut db, l)?;
        drop(db);
        (self.check)(&fence)
    }
    fn write(&self, db: &mut Store, mut l: Ledger) -> ScopeResult<()> {
        let prepared = db.prepared().map_err(io)?;
        let bytes = trim_ledger(
            db, &mut l, &self.limits, prepared.as_ref(),
            prepared.as_ref().map(|u| &u.snapshot.reference),
        )?;
        validate_ledger(&l)?;
        active(db, &l, &l.fence, (self.now)())?;
        let mut batch = WriteBatch::default();
        batch.put(KEY, &bytes);
        db.owner_write(batch).map_err(io)?;
        active(db, &l, &l.fence, (self.now)())?;
        remember_written(db, l, bytes)
    }
    pub fn job(&self, id: &str) -> ScopeResult<ScopeJob> {
        let (f, j) = {
            let db = db_lock(&self.db)?;
            let l = load(&db)?.ok_or(ScopeError::StoreConflict)?;
            active(&db, &l, &l.fence, (self.now)())?;
            let j = l.jobs.get(id).ok_or(ScopeError::StoreConflict)?.job.clone();
            (l.fence.clone(), j)
        };
        (self.check)(&f)?;
        if j.phase == ScopePhase::ScopedReady {
            self.ready_job(id)?;
        }
        Ok(j)
    }
    pub fn prepare(
        &self,
        c: &Cancellation,
        j: &ScopeJob,
        p: Publication,
        u: &Unit,
    ) -> ScopeResult<()> {
        c.check()?;
        (self.check)(&j.fence)?;
        let mut db = db_lock(&self.db)?;
        let mut l = load_for_update(&db)?.ok_or(ScopeError::StoreConflict)?;
        let e = attempt(&db, &l, j, (self.now)())?;
        crate::scope::require_scope_fresh(j, (self.now)())?;
        if u.normalized_facts.is_some()
            || !persisted_stage(&e.job, j)
            || j.phase != ScopePhase::TailAligning
            || j.cursor != j.anchor.cursor
            || j.restored_accounts != j.dependencies.len() as u64
            || !valid_publication(j, &p)
            || !matches!(u.kind.as_str(), "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT")
            || !unit_fence(u, &j.fence)
            || u.snapshot.reference.block.hash != j.anchor.hash
            || u.snapshot.reference.block.number_or_slot != j.anchor.height
            || u.snapshot.reference.block.timestamp_ms != j.anchor.timestamp_ms
            || u.snapshot
                .pools
                .iter()
                .map(|p| p.pool_id.clone())
                .collect::<std::collections::BTreeSet<_>>()
                != j.pool_ids.iter().cloned().collect()
        {
            return Err(ScopeError::StoreConflict);
        }
        db.validate_unit(&u.snapshot, &u.kind).map_err(io)?;
        let unit_hash = hash(u).map_err(io)?;
        if let Some(old) = &l.intent {
            if old.job_id != j.id || old.attempt != j.attempt || old.unit_hash != unit_hash {
                return Err(ScopeError::StoreConflict);
            }
        }
        let retained = db.prepared().map_err(io)?;
        if let Some(old) = &retained {
            if hash(old).map_err(io)? != unit_hash {
                return Err(ScopeError::StoreConflict);
            }
        }
        l.intent = Some(Intent {
            job_id: j.id.clone(),
            attempt: j.attempt,
            session: db.scope_session,
            unit_hash,
            publication: p,
        });
        // Reserve the exact post-commit ledger shape BEFORE external publish.
        // A quota error must not first appear after Kafka has committed.
        let bytes = trim_ledger(
            &db, &mut l, &self.limits, Some(u),
            retained.as_ref().map(|unit| &unit.snapshot.reference),
        )?;
        validate_ledger(&l)?;
        let mut batch = WriteBatch::default();
        batch.put(KEY, &bytes);
        batch.put(
            b"online/prepared",
            serde_json::to_vec(u).map_err(|_| ScopeError::Data)?,
        );
        c.check()?;
        crate::scope::require_scope_fresh(j, (self.now)())?;
        db.owner_write(batch).map_err(io)?;
        remember_written(&mut db, l, bytes)?;
        drop(db);
        (self.check)(&j.fence)?;
        crate::scope::require_scope_fresh(j, (self.now)())?;
        c.check()
    }
    pub fn committed_job(&self, id: &str) -> ScopeResult<ScopeJob> {
        self.ready_job(id)
    }
    pub fn database(&self) -> Arc<Mutex<Store>> {
        self.db.clone()
    }
}
fn committed_projection(l: &Ledger, u: &Unit) -> ScopeResult<Ledger> {
    let mut projected = l.clone();
    let j = &l
        .jobs
        .get(&l.intent.as_ref().ok_or(ScopeError::StoreConflict)?.job_id)
        .ok_or(ScopeError::StoreConflict)?
        .job;
    let intent = projected.intent.take().ok_or(ScopeError::StoreConflict)?;
    let entry = projected
        .jobs
        .get_mut(&j.id)
        .ok_or(ScopeError::StoreConflict)?;
    entry.job.phase = ScopePhase::ScopedReady;
    entry.job.cursor = intent.publication.cursor;
    entry.deadline = 0;
    projected.commits.insert(
        j.id.clone(),
        Commit {
            proof: OnlineScopeCommit {
                job_id: j.id.clone(),
                fence: j.fence.clone(),
                cursor: intent.publication.cursor,
                commit_id: "0".repeat(64),
            },
            attempt: j.attempt,
            session: intent.session,
            unit_hash: intent.unit_hash,
            reference: u.snapshot.reference.clone(),
        },
    );
    // Execution-bank reads are pinned to the current committed snapshot.
    // Retain older jobs and commit proofs for audit without their account payloads.
    projected.data.clear();
    projected.data.insert(j.id.clone(), intent.publication);
    projected.record_native_manifest(&u.snapshot)?;
    Ok(projected)
}
fn unit_fence(u: &Unit, f: &Fence) -> bool {
    let r = &u.snapshot.reference;
    r.block.chain_key == f.chain_key
        && r.owner_service == f.owner
        && r.owner_assignment_version == f.assignment
        && r.online_generation == f.generation
        && r.canonical_epoch == f.canonical_epoch
        && r.writer_epoch == f.writer_epoch
        && r.adapter_set_hash == f.adapter_version
        && r.schema_version.to_string() == f.schema_version
}
impl ScopeStore for OwnerScopeStore {
    fn current(&self, chain: &str) -> ScopeResult<Fence> {
        let f = {
            let db = db_lock(&self.db)?;
            let l = load(&db)?.ok_or(ScopeError::StoreConflict)?;
            active(&db, &l, &l.fence, (self.now)())?;
            if l.fence.chain_key != chain {
                return Err(ScopeError::FenceChanged);
            }
            l.fence.clone()
        };
        (self.check)(&f)?;
        {
            let db = db_lock(&self.db)?;
            let l = load(&db)?.ok_or(ScopeError::StoreConflict)?;
            active(&db, &l, &f, (self.now)())?;
        }
        Ok(f)
    }
    fn admit(&self, a: Admission) -> ScopeResult<ScopeJob> {
        self.current(&a.job.fence.chain_key)?;
        let j = a.job;
        if !valid_job_shape(&j)
            || j.phase != ScopePhase::Admitted
            || j.attempt != 0
            || a.limits != j.budget
        {
            return Err(ScopeError::StoreConflict);
        }
        let mut db = db_lock(&self.db)?;
        let mut l = load_for_update(&db)?.ok_or(ScopeError::StoreConflict)?;
        active(&db, &l, &j.fence, (self.now)())?;
        if let Some(e) = l.jobs.get(&j.id) {
            if !same_identity(&e.job, &j) {
                return Err(ScopeError::StoreConflict);
            }
            let result = e.job.clone();
            drop(db);
            if result.phase == ScopePhase::ScopedReady {
                self.ready_job(&j.id)?;
            }
            return Ok(result);
        }
        if j.budget.max_jobs > self.limits.max_jobs
            || j.budget.max_account_bytes > self.limits.max_account_bytes
        {
            return Err(ScopeError::Budget);
        }
        capacity(&l, "", &j, &j.budget)?;
        l.jobs.insert(
            j.id.clone(),
            Entry {
                job: j.clone(),
                session: db.scope_session,
                deadline: 0,
            },
        );
        self.write(&mut db, l)?;
        drop(db);
        self.current(&j.fence.chain_key)?;
        Ok(j)
    }
    fn claim(&self, id: &str, f: &Fence) -> ScopeResult<ScopeJob> {
        self.current(&f.chain_key)?;
        let mut db = db_lock(&self.db)?;
        let mut l = load_for_update(&db)?.ok_or(ScopeError::StoreConflict)?;
        active(&db, &l, f, (self.now)())?;
        let mut e = l.jobs.get(id).ok_or(ScopeError::StoreConflict)?.clone();
        if e.job.budget.max_jobs > self.limits.max_jobs
            || e.job.budget.max_account_bytes > self.limits.max_account_bytes
        {
            return Err(ScopeError::Budget);
        }
        if e.job.fence != *f {
            return Err(ScopeError::FenceChanged);
        }
        if e.job.phase == ScopePhase::ScopedReady {
            drop(db);
            return self.ready_job(id);
        }
        if !e.job.phase.terminal()
            && e.job.attempt > 0
            && e.session == db.scope_session
            && e.deadline > (self.now)()
        {
            return Err(ScopeError::Busy);
        }
        capacity(&l, id, &e.job, &e.job.budget)?;
        e.job.attempt = e
            .job
            .attempt
            .checked_add(1)
            .ok_or(ScopeError::StoreConflict)?;
        e.job.phase = ScopePhase::Admitted;
        e.session = db.scope_session;
        e.deadline = (self.now)()
            .saturating_add(self.limits.attempt_lease_ms)
            .min(l.until);
        l.jobs.insert(id.into(), e.clone());
        l.data.remove(id);
        l.commits.remove(id);
        self.write(&mut db, l)?;
        Ok(e.job)
    }
    fn checkpoint(&self, j: &ScopeJob) -> ScopeResult<()> {
        self.current(&j.fence.chain_key)?;
        let mut db = db_lock(&self.db)?;
        let mut l = load_for_update(&db)?.ok_or(ScopeError::StoreConflict)?;
        let e = attempt(&db, &l, j, (self.now)())?;
        if !phase_step(e.job.phase, j.phase) || j.restored_accounts > j.dependencies.len() as u64 {
            return Err(ScopeError::StoreConflict);
        }
        let deadline = e.deadline;
        l.jobs.insert(
            j.id.clone(),
            Entry {
                job: j.clone(),
                session: db.scope_session,
                deadline,
            },
        );
        self.write(&mut db, l)
    }
    fn fail(&self, j: &ScopeJob) -> ScopeResult<()> {
        // A cancelled waiter cannot erase a prepared/possibly committed owner intent.
        let mut db = db_lock(&self.db)?;
        let mut l = load_for_update(&db)?.ok_or(ScopeError::StoreConflict)?;
        attempt(&db, &l, j, (self.now)())?;
        if l.intent.as_ref().is_some_and(|i| i.job_id == j.id) {
            return Err(ScopeError::Storage(
                "OWNER_PREPARED_RECONCILE_REQUIRED".into(),
            ));
        }
        if !matches!(j.phase, ScopePhase::Failed | ScopePhase::HeadFirstRequired) {
            return Err(ScopeError::StoreConflict);
        }
        l.jobs.insert(
            j.id.clone(),
            Entry {
                job: j.clone(),
                session: db.scope_session,
                deadline: 0,
            },
        );
        l.data.remove(&j.id);
        self.write(&mut db, l)
    }
    fn publish(&self, c: &Cancellation, j: &ScopeJob, p: Publication) -> ScopeResult<()> {
        c.check()?;
        self.current(&j.fence.chain_key)?;
        crate::scope::require_scope_fresh(j, (self.now)())?;
        self.bridge.as_ref().ok_or(ScopeError::StoreConflict)?(c, j, p)?;
        self.online_commit(c, &j.id)?;
        crate::scope::require_scope_fresh(j, (self.now)())?;
        c.check()
    }
}
impl ProductionTransactions for OwnerScopeStore {
    fn online_commit(&self, c: &Cancellation, id: &str) -> ScopeResult<OnlineScopeCommit> {
        c.check()?;
        let job = self.ready_job(id)?;
        (self.check)(&job.fence)?;
        let proof = {
            let db = db_lock(&self.db)?;
            let l = load(&db)?.ok_or(ScopeError::StoreConflict)?;
            let commit = l.commits.get(id).ok_or(ScopeError::StoreConflict)?;
            active(&db, &l, &job.fence, (self.now)())?;
            let actual = db
                .persisted_snapshot()
                .map_err(io)?
                .ok_or(ScopeError::StoreConflict)?;
            if commit.session != db.scope_session
                || commit.attempt != job.attempt
                || actual.reference != commit.reference
                || commit.proof.cursor != job.cursor
            {
                return Err(ScopeError::StoreConflict);
            }
            commit.proof.clone()
        };
        (self.check)(&job.fence)?;
        crate::scope::require_scope_fresh(&job, (self.now)())?;
        c.check()?;
        Ok(proof)
    }
    fn check_authority(&self, f: &Fence) -> ScopeResult<()> {
        (self.check)(f)?;
        self.current(&f.chain_key).and_then(|current| {
            if current == *f {
                Ok(())
            } else {
                Err(ScopeError::FenceChanged)
            }
        })
    }
    fn ready_job(&self, id: &str) -> ScopeResult<ScopeJob> {
        let job = {
            let db = db_lock(&self.db)?;
            let l = load(&db)?.ok_or(ScopeError::StoreConflict)?;
            let e = l.jobs.get(id).ok_or(ScopeError::StoreConflict)?;
            active(&db, &l, &e.job.fence, (self.now)())?;
            let Some(commit) = l.commits.get(id) else {
                return Err(ScopeError::StoreConflict);
            };
            let actual = db.previous().ok_or(ScopeError::StoreConflict)?;
            let publication = l.data.get(id);
            if e.session != db.scope_session
                || e.job.phase != ScopePhase::ScopedReady
                || commit.session != db.scope_session
                || commit.attempt != e.job.attempt
                || commit.proof.cursor != e.job.cursor
                || actual != commit.reference
                || commit.reference.block.hash != e.job.anchor.hash
                || commit.reference.block.number_or_slot != e.job.anchor.height
                || commit.reference.block.timestamp_ms != e.job.anchor.timestamp_ms
                || publication.is_none_or(|publication| !valid_publication(&e.job, publication))
            {
                return Err(ScopeError::StoreConflict);
            }
            crate::scope::require_scope_fresh(&e.job, (self.now)())?;
            e.job.clone()
        };
        (self.check)(&job.fence)?;
        crate::scope::require_scope_fresh(&job, (self.now)())?;
        Ok(job)
    }
    fn now_ms(&self) -> u64 {
        (self.now)()
    }
}
// Called by Store::apply, before its ONE synchronous owner WriteBatch.
pub(crate) fn apply_scope_batch(
    db: &Store,
    s: &Snapshot,
    c: Option<&Cursor>,
    kind: &str,
    batch: &mut WriteBatch,
) -> xone_domain::Result<()> {
    let Some(mut l) = load_for_update(db).map_err(|e| err(&e.to_string()))? else {
        if kind == "BLOCK_COMMIT" {
            return Err(err("SCOPE_PROOF_REQUIRED"));
        }
        return Ok(());
    };
    if kind == "ONLINE_SCOPE_REVOKED" {
        for e in l.jobs.values_mut() {
            if e.job.phase == ScopePhase::ScopedReady {
                e.job.phase = ScopePhase::Failed;
                e.job.failure = "ONLINE_SCOPE_REVOKED".into();
            }
        }
        batch.put(
            KEY,
            encoded(&l, l.max_bytes).map_err(|e| err(&e.to_string()))?,
        );
        return Ok(());
    }
    let Some(intent) = l.intent.take() else {
        if kind == "BLOCK_COMMIT" {
            return Err(err("SCOPE_PROOF_REQUIRED"));
        }
        return Ok(());
    };
    let Some(c) = c else {
        return Err(err("SCOPE_OWNER_CURSOR_REQUIRED"));
    };
    if kind == "BLOCK_COMMIT" {
        // The uncommitted batch already stages the next journal cursor. Read
        // its durable predecessor even on reopen, when the head is hidden.
        // The independent Bank WAL position is checked against evidence below.
        if let Some(raw) = db.db.get_pinned(b"online/cursor").map_err(|_| err("ROCKSDB_READ"))? {
            let previous: Cursor =
                serde_json::from_slice(&raw).map_err(|_| err("JOURNAL_CURSOR_CORRUPT"))?;
            if c.topic != previous.topic
                || c.partition != previous.partition
                || c.offset <= previous.offset
            {
                return Err(err("BLOCK_CURSOR_NOT_ADVANCING"));
            }
        }
    }
    let u = Unit {
        kind: kind.into(),
        snapshot: s.clone(),
        normalized_facts: None,
    };
    if hash(&u)? != intent.unit_hash {
        return Err(err("SCOPE_PREPARED_UNIT_MISMATCH"));
    }
    let e = l
        .jobs
        .get_mut(&intent.job_id)
        .ok_or_else(|| err("SCOPE_JOB_MISSING"))?;
    if e.job.attempt != intent.attempt
        || e.session != intent.session
        || !unit_fence(&u, &e.job.fence)
    {
        return Err(err("SCOPE_PREPARED_ATTEMPT_MISMATCH"));
    }
    // Reconciliation after reopen records the observed outcome but grants no live
    // authority; same-session normal apply rechecks deadline and original TTL.
    if intent.session == db.scope_session {
        if (db.scope_now)() >= e.deadline {
            return Err(err("SCOPE_ATTEMPT_EXPIRED"));
        }
        active(db, &l, &intent.publication.fence, (db.scope_now)())
            .map_err(|e| err(&e.to_string()))?;
        crate::scope::require_scope_fresh(&l.jobs[&intent.job_id].job, (db.scope_now)())
            .map_err(|e| err(&e.to_string()))?;
    }
    let e = l
        .jobs
        .get_mut(&intent.job_id)
        .ok_or_else(|| err("SCOPE_JOB_MISSING"))?;
    e.job.cursor = intent.publication.cursor;
    e.job.phase = ScopePhase::ScopedReady;
    e.deadline = 0;
    let proof = OnlineScopeCommit {
        job_id: intent.job_id.clone(),
        fence: e.job.fence.clone(),
        cursor: intent.publication.cursor,
        commit_id: hash(&(intent.unit_hash.clone(), c, intent.attempt, intent.session))?,
    };
    if let Ok(evidence) = serde_json::from_str::<crate::service::StreamEvidence>(&s.source) {
        if proof.cursor != evidence.wal_cursor {
            return Err(err("SCOPE_WAL_CURSOR_MISMATCH"));
        }
        let stored = StoredWalCommit { reference: s.reference.clone(), proof: proof.clone() };
        batch.put(
            NATIVE_WAL_CHECKPOINT_KEY,
            serde_json::to_vec(&stored).map_err(|_| err("SCOPE_WAL_CHECKPOINT_ENCODING"))?,
        );
    }
    let published = s
        .pools
        .iter()
        .map(|p| p.pool_id.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    l.demands.retain(|_, ids| {
        ids.retain(|id| !published.contains(id.as_str()));
        !ids.is_empty()
    });
    l.record_native_manifest(s)
        .map_err(|error| err(&error.to_string()))?;
    l.commits.insert(
        intent.job_id.clone(),
        Commit {
            proof,
            attempt: intent.attempt,
            session: intent.session,
            unit_hash: intent.unit_hash,
            reference: s.reference.clone(),
        },
    );
    l.data.clear();
    l.data.insert(intent.job_id, intent.publication);
    batch.put(
        KEY,
        encoded(&l, l.max_bytes).map_err(|e| err(&e.to_string()))?,
    );
    Ok(())
}
pub(crate) fn after_apply(db: &Store, s: &Snapshot, kind: &str) -> xone_domain::Result<bool> {
    if kind == "ONLINE_SCOPE_REVOKED" {
        return Ok(false);
    }
    // Preserve the baseline contract exactly. A same-generation ready job
    // from a prior scope session makes the store unavailable, and an expired
    // job still fails the freshness/active checks. BLOCK_COMMIT uses the
    // stricter exact-publication lookup below.
    if kind != "BLOCK_COMMIT" {
        if let Some(l) = load(db).map_err(|e| err(&e.to_string()))? {
            if let Some(e) = l.jobs.values().find(|e| {
                e.job.phase == ScopePhase::ScopedReady
                    && e.job.fence.generation == s.reference.online_generation
            }) {
                if e.session != db.scope_session {
                    return Ok(false);
                }
                active(db, &l, &e.job.fence, (db.scope_now)())
                    .map_err(|e| err(&e.to_string()))?;
                crate::scope::require_scope_fresh(&e.job, (db.scope_now)())
                    .map_err(|e| err(&e.to_string()))?;
            }
        }
        return Ok(true);
    }
    let Some(l) = load(db).map_err(|e| err(&e.to_string()))? else {
        return Err(err("SCOPE_PROOF_REQUIRED"));
    };
    {
        // A generation can contain several Banks and therefore several jobs.
        // Select only the commit for this exact publication reference. Looking
        // up the first ready job by generation can bless an older Bank proof.
        let Some(commit) = l.commits.values().find(|commit| {
            commit.reference == s.reference
                && l.jobs.get(&commit.proof.job_id).is_some_and(|entry| {
                    entry.job.phase == ScopePhase::ScopedReady
                        && entry.job.attempt == commit.attempt
                        && entry.session == commit.session
                        && entry.job.cursor == commit.proof.cursor
                        && l.data.get(&commit.proof.job_id).is_some_and(|publication| {
                            valid_publication(&entry.job, publication)
                        })
                })
        }) else {
            return Err(err("SCOPE_PROOF_REQUIRED"));
        };
        let entry = l
            .jobs
            .get(&commit.proof.job_id)
            .ok_or_else(|| err("SCOPE_JOB_MISSING"))?;
        if commit.session != db.scope_session || entry.session != db.scope_session {
            return Ok(false);
        }
        active(db, &l, &entry.job.fence, (db.scope_now)())
            .map_err(|e| err(&e.to_string()))?;
        crate::scope::require_scope_fresh(&entry.job, (db.scope_now)())
            .map_err(|e| err(&e.to_string()))?;
    }
    Ok(true)
}
pub(crate) fn discard_scope_intent(db: &mut Store) -> xone_domain::Result<()> {
    if let Some(mut l) = load_for_update(db).map_err(|e| err(&e.to_string()))? {
        if let Some(i) = l.intent.take() {
            if let Some(e) = l.jobs.get_mut(&i.job_id) {
                e.job.phase = ScopePhase::Failed;
                e.job.failure = "OWNER_RECONCILED_NOT_COMMITTED".into();
                e.deadline = 0;
            }
            let mut b = WriteBatch::default();
            b.put(
                KEY,
                encoded(&l, l.max_bytes).map_err(|e| err(&e.to_string()))?,
            );
            b.delete(b"online/prepared");
            db.owner_write(b)?;
        }
    }
    Ok(())
}
#[derive(Serialize, Deserialize)]
struct EmbeddedAuthority {
    session: u64,
    fence: Fence,
    until: u64,
}
impl Store {
    pub(crate) fn issue_embedded_scope(
        &mut self,
        f: &Fence,
        until: u64,
    ) -> xone_domain::Result<()> {
        if self.uncertain || self.prepared()?.is_some() {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        if self
            .persisted_snapshot()?
            .is_some_and(|s| s.reference.online_generation >= f.generation)
        {
            return Err(err("SCOPE_AUTHORITY_GENERATION"));
        }
        let mut b = WriteBatch::default();
        b.put(
            b"scope/embedded-authority",
            serde_json::to_vec(&EmbeddedAuthority {
                session: self.scope_session,
                fence: f.clone(),
                until,
            })
            .map_err(|_| err("STATE_ENCODING"))?,
        );
        self.owner_write(b)
    }
    pub(crate) fn check_embedded_scope(&self, expected: Option<&Fence>) -> xone_domain::Result<()> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let raw = self
            .db
            .get(b"scope/embedded-authority")
            .map_err(|_| err("SCOPE_AUTHORITY_READ"))?
            .ok_or_else(|| err("SCOPE_AUTHORITY_MISSING"))?;
        let actual: EmbeddedAuthority =
            serde_json::from_slice(&raw).map_err(|_| err("SCOPE_AUTHORITY_CORRUPT"))?;
        if actual.session != self.scope_session
            || (self.scope_now)() >= actual.until
            || expected.is_some_and(|f| *f != actual.fence)
        {
            return Err(err("SCOPE_AUTHORITY_CHANGED"));
        }
        Ok(())
    }
}
impl Store {
    pub(crate) fn check_retained_scope(
        &self,
        reference: &SnapshotRef,
        target_slot: u64,
        chain_identity: &str,
    ) -> xone_domain::Result<()> {
        if self.uncertain
            || self.previous().as_ref() != Some(reference)
            || self
                .current()
                .is_none_or(|snapshot| snapshot.reference != *reference)
        {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        let now = (self.scope_now)();
        let raw = self
            .db
            .get(b"scope/embedded-authority")
            .map_err(|_| err("SCOPE_AUTHORITY_READ"))?
            .ok_or_else(|| err("SCOPE_AUTHORITY_MISSING"))?;
        let authority: EmbeddedAuthority =
            serde_json::from_slice(&raw).map_err(|_| err("SCOPE_AUTHORITY_CORRUPT"))?;
        if authority.session != self.scope_session
            || now >= authority.until
            || !retained_fence_matches(reference, &authority.fence, chain_identity)
        {
            return Err(err("SCOPE_AUTHORITY_CHANGED"));
        }
        let ledger = load(self)
            .map_err(|e| err(&e.to_string()))?
            .ok_or_else(|| err("SCOPE_LEDGER_REQUIRED"))?;
        if ledger.session != self.scope_session
            || now >= ledger.until
            || !retained_fence_matches(reference, &ledger.fence, chain_identity)
            || authority.fence.chain_identity != ledger.fence.chain_identity
        {
            return Err(err("SCOPE_COMMIT_ATTEMPT_CHANGED"));
        }
        let commit = ledger
            .commits
            .values()
            .find(|commit| commit.reference == *reference && commit.session == self.scope_session)
            .ok_or_else(|| err("SCOPE_COMMIT_PROOF_MISSING"))?;
        let entry = ledger
            .jobs
            .get(&commit.proof.job_id)
            .ok_or_else(|| err("SCOPE_JOB_MISSING"))?;
        if entry.session != self.scope_session
            || !retained_fence_matches(reference, &commit.proof.fence, chain_identity)
            || !retained_fence_matches(reference, &entry.job.fence, chain_identity)
            || commit.proof.fence.chain_identity != ledger.fence.chain_identity
            || entry.job.fence.chain_identity != ledger.fence.chain_identity
            || commit.proof.cursor != entry.job.cursor
            || ledger
                .data
                .get(&commit.proof.job_id)
                .is_none_or(|publication| !valid_publication(&entry.job, publication))
        {
            return Err(err("SCOPE_COMMIT_ATTEMPT_CHANGED"));
        }
        let same_ready_attempt = entry.job.phase == ScopePhase::ScopedReady
            && entry.job.attempt == commit.attempt;
        let updating_attempt = entry.job.attempt > commit.attempt
            && retained_attempt_phase_is_active(entry.job.phase)
            && entry.deadline > now;
        if (!same_ready_attempt && !updating_attempt)
            || require_scope_fresh(&entry.job, now).is_err()
        {
            return Err(err("SCOPE_COMMIT_ATTEMPT_CHANGED"));
        }
        if let Some(prepared) = self.prepared()? {
            let valid = match prepared.kind.as_str() {
                "ONLINE_BASELINE_COMMIT" => {
                    retained_scope_child(reference, &prepared.snapshot.reference, target_slot)
                }
                "BLOCK_COMMIT" => {
                    let next = &prepared.snapshot.reference;
                    direct_block_child(&reference.block, &next.block)
                        && reference.journal_seq.checked_add(1) == Some(next.journal_seq)
                        && next.online_generation == reference.online_generation
                        && next.writer_epoch == reference.writer_epoch
                        && next.canonical_epoch == reference.canonical_epoch
                        && next.scope_hash == reference.scope_hash
                        && next.adapter_set_hash == reference.adapter_set_hash
                        && next.owner_service == reference.owner_service
                        && next.owner_assignment_version == reference.owner_assignment_version
                        && next.block.number_or_slot == target_slot
                }
                _ => false,
            };
            if !valid {
                return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
            }
        }
        Ok(())
    }

    pub(crate) fn settled_scope(&self, reference: &SnapshotRef) -> xone_domain::Result<()> {
        let ledger = load(self)
            .map_err(|e| err(&e.to_string()))?
            .ok_or_else(|| err("SCOPE_LEDGER_REQUIRED"))?;
        if ledger.intent.is_some()
            || self.prepared()?.is_some()
            || self.previous().as_ref() != Some(reference)
        {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        self.checked_scope_commit(&ledger, reference)?;
        Ok(())
    }

    pub(crate) fn check_scope_snapshot(&self, reference: &SnapshotRef) -> xone_domain::Result<()> {
        let l = load(self)
            .map_err(|e| err(&e.to_string()))?
            .ok_or_else(|| err("SCOPE_LEDGER_REQUIRED"))?;
        self.checked_scope_commit(&l, reference)?;
        Ok(())
    }

    fn checked_scope_commit<'a>(
        &self,
        l: &'a Ledger,
        reference: &SnapshotRef,
    ) -> xone_domain::Result<&'a Commit> {
        active(self, l, &l.fence, (self.scope_now)()).map_err(|e| err(&e.to_string()))?;
        let commit = l
            .commits
            .values()
            .find(|p| p.reference == *reference && p.session == self.scope_session)
            .ok_or_else(|| err("SCOPE_COMMIT_PROOF_MISSING"))?;
        let job = &l
            .jobs
            .get(&commit.proof.job_id)
            .ok_or_else(|| err("SCOPE_JOB_MISSING"))?
            .job;
        if job.fence != l.fence
            || job.phase != ScopePhase::ScopedReady
            || job.attempt != commit.attempt
            || commit.proof.cursor != job.cursor
            || l.data
                .get(&commit.proof.job_id)
                .is_none_or(|publication| !valid_publication(job, publication))
        {
            return Err(err("SCOPE_COMMIT_ATTEMPT_CHANGED"));
        }
        crate::scope::require_scope_fresh(job, (self.scope_now)())
            .map_err(|e| err(&e.to_string()))?;
        Ok(commit)
    }

    pub(crate) fn execution_bank_accounts(
        &self,
        snapshot: &Snapshot,
        keys: &std::collections::BTreeSet<&str>,
    ) -> xone_domain::Result<serde_json::Value> {
        let reference = &snapshot.reference;
        if self.current().as_ref().map(|s| &s.reference) != Some(reference) {
            return Err(err("BANK_REFERENCE_CHANGED"));
        }
        let evidence: crate::service::StreamEvidence = serde_json::from_str(&snapshot.source)
            .map_err(|_| err("SCOPE_RAW_PROVENANCE_REQUIRED"))?;
        let ledger = load(self)
            .map_err(|e| err(&e.to_string()))?
            .ok_or_else(|| err("SCOPE_LEDGER_REQUIRED"))?;
        let commit = self.checked_scope_commit(&ledger, reference)?;
        let publication = ledger
            .data
            .get(&commit.proof.job_id)
            .ok_or_else(|| err("SCOPE_COMMIT_PROOF_MISSING"))?;
        if publication.anchor.height != reference.block.number_or_slot
            || publication.anchor.hash != reference.block.hash
            || commit.proof.cursor != evidence.wal_cursor
        {
            return Err(err("SCOPE_COMMIT_PROOF_MISSING"));
        }
        let mut accounts = BTreeMap::new();
        for row in publication
            .accounts
            .iter()
            .filter(|row| keys.contains(row.id.as_str()))
        {
            let account: crate::bank_manifest::ManifestAccount =
                serde_json::from_slice(&row.data).map_err(|_| err("BANK_ACCOUNT_DATA"))?;
            if row.anchor != publication.anchor || account.pubkey != row.id {
                return Err(err("BANK_ACCOUNT_DATA"));
            }
            let digest = hash(&(
                &account.owner,
                account.lamports,
                account.executable,
                account.rent_epoch,
                &account.data_base64,
            ))?;
            if accounts
                .insert(
                    row.id.clone(),
                    serde_json::json!({
                        "writeSlot":account.write_slot,"writeBankId":account.write_bank_id,
                        "writeVersion":account.write_version,"accountSha256":digest,
                    }),
                )
                .is_some()
            {
                return Err(err("BANK_ACCOUNT_DATA"));
            }
        }
        if accounts.is_empty() {
            return Err(err("BANK_SCOPE_INCOMPLETE"));
        }
        Ok(serde_json::json!({
            "version":1,"snapshotRef":reference,"source":evidence,"accounts":accounts,
        }))
    }
}
/// Sealed capability minted from the actual committed owner batch, not a cursor
/// supplied by a transport. Fields cannot be constructed outside this crate.
#[derive(Clone, Debug, Serialize)]
pub struct CommittedWal {
    pub(crate) chain: String,
    pub(crate) source_id: String,
    pub(crate) session_id: String,
    pub(crate) wal_generation: u64,
    pub(crate) cursor: crate::stream::WalCursor,
    pub(crate) bank: crate::stream::BankId,
    pub(crate) blockhash: String,
    pub(crate) commit_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) finalized_witness: Option<crate::rpc::FinalizedBankWitness>,
}
const NATIVE_WAL_CHECKPOINT_KEY: &[u8] = b"scope/native-wal-checkpoint/v1";

#[derive(Serialize, Deserialize)]
struct StoredWalCommit {
    reference: SnapshotRef,
    proof: OnlineScopeCommit,
}

fn wal_reference_matches(saved: &SnapshotRef, current: &SnapshotRef) -> bool {
    if saved.journal_seq > current.journal_seq {
        return false;
    }
    let mut reference = current.clone();
    reference.journal_seq = saved.journal_seq;
    &reference == saved
}

impl CommittedWal {
    fn from_evidence(
        snapshot: &Snapshot,
        evidence: crate::service::StreamEvidence,
        proof: &OnlineScopeCommit,
    ) -> xone_domain::Result<Self> {
        if proof.cursor != evidence.wal_cursor {
            return Err(err("SCOPE_WAL_CURSOR_MISMATCH"));
        }
        Ok(Self {
            chain: snapshot.reference.block.chain_key.clone(),
            source_id: evidence.source_id,
            session_id: evidence.session_id,
            wal_generation: evidence.wal_generation,
            cursor: crate::stream::WalCursor {
                sequence: evidence.wal_cursor,
                record_sha256: evidence.wal_record_sha256,
            },
            bank: crate::stream::BankId {
                slot: snapshot.reference.block.number_or_slot,
                bank_id: evidence.bank_id,
            },
            blockhash: snapshot.reference.block.hash.clone(),
            commit_id: proof.commit_id.clone(),
            finalized_witness: evidence.finalized_witness,
        })
    }
}
impl Store {
    pub fn committed_wal(&self) -> xone_domain::Result<CommittedWal> {
        let snapshot = self
            .persisted_snapshot()?
            .ok_or_else(|| err("SCOPE_COMMIT_PROOF_MISSING"))?;
        let evidence: crate::service::StreamEvidence = serde_json::from_str(&snapshot.source)
            .map_err(|_| err("SCOPE_RAW_PROVENANCE_REQUIRED"))?;
        let l = load(self)
            .map_err(|e| err(&e.to_string()))?
            .ok_or_else(|| err("SCOPE_LEDGER_REQUIRED"))?;
        let proof = self.checked_scope_commit(&l, &snapshot.reference)?;
        CommittedWal::from_evidence(&snapshot, evidence, &proof.proof)
    }

    // Archive and WAL recovery use the durable receipt even after the online
    // scope's session, lease, or freshness has been invalidated.
    pub(crate) fn recover_committed_wal(&self) -> xone_domain::Result<CommittedWal> {
        let snapshot = self
            .persisted_snapshot()?
            .ok_or_else(|| err("SCOPE_COMMIT_PROOF_MISSING"))?;
        let evidence = serde_json::from_str::<crate::service::StreamEvidence>(&snapshot.source)
            .map_err(|_| err("SCOPE_RAW_PROVENANCE_REQUIRED"))?;
        if let Some(raw) = self
            .db
            .get(NATIVE_WAL_CHECKPOINT_KEY)
            .map_err(|_| err("SCOPE_WAL_CHECKPOINT_READ"))?
        {
            let stored: StoredWalCommit =
                serde_json::from_slice(&raw).map_err(|_| err("SCOPE_WAL_CHECKPOINT_ENCODING"))?;
            if !wal_reference_matches(&stored.reference, &snapshot.reference) {
                return Err(err("SCOPE_WAL_CHECKPOINT_BINDING"));
            }
            return CommittedWal::from_evidence(&snapshot, evidence, &stored.proof);
        }
        let ledger = load(self)
            .map_err(|e| err(&e.to_string()))?
            .ok_or_else(|| err("SCOPE_LEDGER_REQUIRED"))?;
        let commit = ledger.commits.values()
            .filter(|commit| {
                wal_reference_matches(&commit.reference, &snapshot.reference)
                    && commit.proof.cursor == evidence.wal_cursor
            })
            .max_by_key(|commit| commit.reference.journal_seq)
            .ok_or_else(|| err("SCOPE_COMMIT_PROOF_MISSING"))?;
        CommittedWal::from_evidence(&snapshot, evidence, &commit.proof)
    }
    pub(crate) fn protected_wal_sessions(
        &self,
    ) -> xone_domain::Result<std::collections::BTreeSet<String>> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let mut sessions = std::collections::BTreeSet::new();
        if let Some(s) = self.persisted_snapshot()? {
            if let Ok(e) = serde_json::from_str::<crate::service::StreamEvidence>(&s.source) {
                sessions.insert(e.session_id);
            }
        }
        if let Some(u) = self.prepared()? {
            if let Ok(e) =
                serde_json::from_str::<crate::service::StreamEvidence>(&u.snapshot.source)
            {
                sessions.insert(e.session_id);
            }
        }
        if let Some(l) = load(self).map_err(|e| err(&e.to_string()))? {
            for entry in l.jobs.values().filter(|entry| l.job_needs_native_input(entry)) {
                if let Some(session) = entry.job.buffer_id.split('/').next() {
                    if !session.is_empty() {
                        sessions.insert(session.into());
                    }
                }
            }
        }
        Ok(sessions)
    }
}

impl Store {
    pub(crate) fn scope_demands(&self) -> xone_domain::Result<Vec<String>> {
        Ok(load(self)
            .map_err(|e| err(&e.to_string()))?
            .map(|l| l.demands.values().flatten().cloned().collect())
            .unwrap_or_default())
    }
    pub(crate) fn request_scope(
        &mut self,
        ids: &[String],
        expected: u64,
        max_pools: usize,
        admitted: &std::collections::BTreeSet<&str>,
    ) -> xone_domain::Result<()> {
        let mut l = load_for_update(self)
            .map_err(|e| err(&e.to_string()))?
            .ok_or_else(|| err("SCOPE_LEDGER_REQUIRED"))?;
        if l.fence.generation != expected
            || self
                .previous()
                .is_none_or(|r| r.online_generation != expected)
        {
            return Err(err("POOL_SCOPE_GENERATION_CHANGED"));
        }
        let mut pending: std::collections::BTreeSet<_> =
            l.demands.values().flatten().cloned().collect();
        let existing_count = pending.len();
        pending.retain(|id| admitted.contains(id.as_str()));
        let removed = pending.len() != existing_count;
        let admitted_count = pending.len();
        pending.extend(ids.iter().cloned());
        if !removed && pending.len() == admitted_count {
            return Ok(());
        }
        if pending.len() > max_pools {
            return Err(err("SCOPE_DEMAND_BUDGET"));
        }
        let pending: Vec<_> = pending.into_iter().collect();
        let id = hash(&(expected, &pending))?;
        l.demands = BTreeMap::from([(id, pending)]);
        let mut batch = WriteBatch::default();
        batch.put(
            KEY,
            encoded(&l, l.max_bytes).map_err(|e| err(&e.to_string()))?,
        );
        self.owner_write(batch)
    }
}

#[derive(Serialize)]
pub(crate) struct NativeReclamationWatermark {
    pub(crate) reference: SnapshotRef,
    pub(crate) source_id: String,
}

impl Store {
    pub(crate) fn protected_manifest_hashes(
        &self,
    ) -> xone_domain::Result<std::collections::BTreeSet<String>> {
        let snapshot = self.persisted_snapshot()?;
        self.protected_manifest_hashes_for(snapshot.as_ref(), true)
    }

    fn protected_manifest_hashes_for(
        &self,
        snapshot: Option<&Snapshot>,
        include_terminal_jobs: bool,
    ) -> xone_domain::Result<BTreeSet<String>> {
        let mut refs = std::collections::BTreeSet::new();
        if let Some(s) = snapshot {
            refs.insert(s.reference.block.hash.clone());
        }
        if let Some(u) = self.prepared()? {
            refs.insert(u.snapshot.reference.block.hash);
        }
        if let Some(l) = load(self).map_err(|e| err(&e.to_string()))? {
            refs.extend(
                l.jobs
                    .values()
                    .filter(|entry| include_terminal_jobs || l.job_needs_native_input(entry))
                    .map(|entry| entry.job.anchor.hash.clone()),
            );
            refs.extend(l.manifests.values().map(|m| m.blockhash.clone()));
        }
        for handoff in self.archive_handoffs()?.into_values() {
            refs.insert(handoff.proof.blockhash);
            refs.extend(handoff.refs.into_iter().map(|reference| reference.blockhash));
        }
        Ok(refs)
    }

    pub(crate) fn native_reclamation_state(
        &self,
        chain_key: &str,
        writer_epoch: Option<u64>,
        genesis_hash: &str,
    ) -> xone_domain::Result<(BTreeSet<String>, Option<NativeReclamationWatermark>)> {
        let snapshot = self.persisted_snapshot()?;
        if snapshot
            .as_ref()
            .is_some_and(|s| s.reference.block.chain_key != chain_key)
        {
            return Err(err("SOURCE_RECLAMATION_OWNER_BINDING"));
        }
        let refs = self.protected_manifest_hashes_for(snapshot.as_ref(), false)?;
        let Some(snapshot) = snapshot.filter(|s| Some(s.reference.writer_epoch) == writer_epoch)
        else {
            return Ok((refs, None));
        };
        let Some(raw) = self
            .db
            .get(NATIVE_WAL_CHECKPOINT_KEY)
            .map_err(|_| err("SCOPE_WAL_CHECKPOINT_READ"))?
        else {
            return Ok((refs, None));
        };
        let checkpoint: StoredWalCommit =
            serde_json::from_slice(&raw).map_err(|_| err("SCOPE_WAL_CHECKPOINT_ENCODING"))?;
        // A revocation carries forward the prior snapshot bytes with a new sequence.
        // Recovery can use that older receipt. Reclamation authority requires exact equality.
        if checkpoint.reference != snapshot.reference {
            return Ok((refs, None));
        }
        let reference = &snapshot.reference;
        if checkpoint.proof.fence
            != (Fence {
                chain_key: reference.block.chain_key.clone(),
                chain_identity: genesis_hash.to_owned(),
                owner: reference.owner_service.clone(),
                assignment: reference.owner_assignment_version,
                generation: reference.online_generation,
                canonical_epoch: reference.canonical_epoch,
                writer_epoch: reference.writer_epoch,
                adapter_version: reference.adapter_set_hash.clone(),
                schema_version: reference.schema_version.to_string(),
            })
        {
            return Err(err("SCOPE_WAL_CHECKPOINT_BINDING"));
        }
        let evidence = serde_json::from_str(&snapshot.source)
            .map_err(|_| err("SCOPE_RAW_PROVENANCE_REQUIRED"))?;
        let committed = CommittedWal::from_evidence(&snapshot, evidence, &checkpoint.proof)?;
        Ok((
            refs,
            Some(NativeReclamationWatermark {
                reference: snapshot.reference,
                source_id: committed.source_id,
            }),
        ))
    }
}
impl Store {
    pub(crate) fn scope_generation_floor(&self) -> xone_domain::Result<u64> {
        let mut floor = load(self)
            .map_err(|e| err(&e.to_string()))?
            .map_or(0, |l| l.fence.generation);
        if let Some(raw) = self
            .db
            .get(b"scope/embedded-authority")
            .map_err(|_| err("SCOPE_AUTHORITY_READ"))?
        {
            let a: EmbeddedAuthority =
                serde_json::from_slice(&raw).map_err(|_| err("SCOPE_AUTHORITY_CORRUPT"))?;
            floor = floor.max(a.fence.generation);
        }
        Ok(floor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NativeManifestRef {
    pub filename: String,
    pub blockhash: String,
    pub sha256: String,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pool_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub load_pool_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub catalog_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_transition: Option<ScopeTransitionProof>,
}

const ARCHIVE_HANDOFFS_KEY: &[u8] = b"scope/native-archive-handoffs/v1";

// A stored handoff can restore the receipt inside this module. Keep public
// CommittedWal construction restricted to owner-issued capabilities.
#[derive(Serialize, Deserialize)]
#[serde(remote = "CommittedWal", deny_unknown_fields)]
struct StoredArchiveWal {
    chain: String,
    source_id: String,
    session_id: String,
    wal_generation: u64,
    cursor: crate::stream::WalCursor,
    bank: crate::stream::BankId,
    blockhash: String,
    commit_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finalized_witness: Option<crate::rpc::FinalizedBankWitness>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingArchiveHandoff {
    #[serde(with = "StoredArchiveWal")]
    pub proof: CommittedWal,
    pub refs: Vec<NativeManifestRef>,
}

impl Store {
    pub(crate) fn archive_handoffs(
        &self,
    ) -> xone_domain::Result<BTreeMap<String, PendingArchiveHandoff>> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let Some(raw) = self.db.get(ARCHIVE_HANDOFFS_KEY)
            .map_err(|_| err("WAL_ARCHIVE_HANDOFF_READ"))?
        else {
            return Ok(BTreeMap::new());
        };
        let pending: BTreeMap<String, PendingArchiveHandoff> = serde_json::from_slice(&raw)
            .map_err(|_| err("WAL_ARCHIVE_HANDOFF_ENCODING"))?;
        for (name, handoff) in &pending {
            if name != &crate::wal_segments::owner_segment_name(&handoff.proof)
                || std::path::Path::new(name).file_name().and_then(|part| part.to_str())
                    != Some(name.as_str())
                || handoff.refs.is_empty()
            {
                return Err(err("WAL_ARCHIVE_HANDOFF_BINDING"));
            }
        }
        Ok(pending)
    }


    // Called with the owner actor held, after reconciling prepared publication and
    // confirming that the active WAL directory is absent.
    pub(crate) fn defer_archive_handoff(&mut self, max_segments: usize) -> xone_domain::Result<usize> {
        let mut pending = self.archive_handoffs()?;
        let Some(mut ledger) = load_for_update(self).map_err(|e| err(&e.to_string()))? else {
            return Ok(pending.len());
        };
        if ledger.manifests.is_empty() {
            return Ok(pending.len());
        }
        let proof = self.recover_committed_wal()?;
        let name = crate::wal_segments::owner_segment_name(&proof);
        if pending.contains_key(&name) {
            return Err(err("WAL_ARCHIVE_HANDOFF_BINDING"));
        }
        if pending.len() >= max_segments {
            return Err(err("WAL_ARCHIVE_HANDOFF_LIMIT"));
        }
        let refs = std::mem::take(&mut ledger.manifests).into_values().collect();
        pending.insert(name, PendingArchiveHandoff { proof, refs });
        let handoffs = serde_json::to_vec(&pending).map_err(|_| err("WAL_ARCHIVE_HANDOFF_ENCODING"))?;
        // Bound the separate history registry using the site's owner metadata budget.
        if handoffs.len() as u64 > ledger.max_bytes {
            return Err(err("WAL_ARCHIVE_HANDOFF_LIMIT"));
        }
        let mut batch = WriteBatch::default();
        batch.put(KEY, encoded(&ledger, ledger.max_bytes).map_err(|e| err(&e.to_string()))?);
        batch.put(ARCHIVE_HANDOFFS_KEY, handoffs);
        self.owner_write(batch)?;
        Ok(pending.len())
    }

    pub(crate) fn finish_archive_handoff(&mut self, name: &str, commit_id: &str) -> xone_domain::Result<()> {
        let mut pending = self.archive_handoffs()?;
        if pending.get(name).is_none_or(|handoff| handoff.proof.commit_id != commit_id) {
            return Err(err("WAL_ARCHIVE_HANDOFF_BINDING"));
        }
        pending.remove(name);
        let mut batch = WriteBatch::default();
        if pending.is_empty() {
            batch.delete(ARCHIVE_HANDOFFS_KEY);
        } else {
            batch.put(ARCHIVE_HANDOFFS_KEY, serde_json::to_vec(&pending)
                .map_err(|_| err("WAL_ARCHIVE_HANDOFF_ENCODING"))?);
        }
        self.owner_write(batch)
    }

    pub(crate) fn active_manifest_refs(&self) -> xone_domain::Result<Vec<NativeManifestRef>> {
        Ok(load(self)
            .map_err(|e| err(&e.to_string()))?
            .map(|l| l.manifests.values().cloned().collect())
            .unwrap_or_default())
    }
    pub(crate) fn release_manifest_refs(
        &mut self,
        archived: &[NativeManifestRef],
    ) -> xone_domain::Result<()> {
        let Some(mut l) = load_for_update(self).map_err(|e| err(&e.to_string()))? else {
            return Ok(());
        };
        for item in archived {
            if l.manifests
                .get(&item.filename)
                .is_some_and(|current| current.sha256 == item.sha256)
            {
                l.manifests.remove(&item.filename);
            }
        }
        let mut batch = WriteBatch::default();
        batch.put(
            KEY,
            encoded(&l, l.max_bytes).map_err(|e| err(&e.to_string()))?,
        );
        self.owner_write(batch)
    }
}

#[cfg(test)]
pub(crate) fn prepare_test_scope(
    db: Arc<Mutex<Store>>,
    unit: &Unit,
    cursor: &Cursor,
) -> ScopeResult<()> {
    let snapshot = &unit.snapshot;
    let reference = &snapshot.reference;
    let fence = Fence {
        chain_key: reference.block.chain_key.clone(),
        chain_identity: "localnet".into(),
        owner: reference.owner_service.clone(),
        assignment: reference.owner_assignment_version,
        generation: reference.online_generation,
        canonical_epoch: reference.canonical_epoch,
        writer_epoch: reference.writer_epoch,
        adapter_version: reference.adapter_set_hash.clone(),
        schema_version: reference.schema_version.to_string(),
    };
    let mut pool_ids = snapshot
        .pools
        .iter()
        .map(|pool| pool.pool_id.clone())
        .collect::<Vec<_>>();
    pool_ids.sort();
    let budget = ScopeLimits {
        max_jobs: 16,
        max_account_bytes: 4096,
        max_tail_events: 16,
        max_tail_bytes: 4096,
        max_tail_age_ms: u64::MAX,
        max_baseline_age_ms: u64::MAX,
        shard_accounts: 1,
    };
    let anchor = ScopeAnchor {
        height: reference.block.number_or_slot,
        hash: reference.block.hash.clone(),
        timestamp_ms: reference.block.timestamp_ms,
        cursor: u64::try_from(cursor.offset).map_err(|_| ScopeError::Data)?,
    };
    let dependencies = vec![ScopeDependency {
        id: "account".into(),
        max_bytes: 1,
    }];
    let mut job = ScopeJob {
        id: String::new(),
        fence: fence.clone(),
        anchor: anchor.clone(),
        pool_ids: pool_ids.clone(),
        budget: budget.clone(),
        history_after: 0,
        dependencies: dependencies.clone(),
        reserved_bytes: 1,
        phase: ScopePhase::TailAligning,
        attempt: 1,
        buffer_id: format!("test-buffer-{}", reference.journal_seq),
        baseline_hash: "0".repeat(64),
        cursor: anchor.cursor,
        restored_accounts: dependencies.len() as u64,
        failure: String::new(),
        history_gap: None,
    };
    job.id = scope_job_id(&job);
    let publication = Publication {
        fence: fence.clone(),
        anchor: anchor.clone(),
        pool_ids,
        dependencies: dependencies.clone(),
        accounts: vec![ScopeAccount {
            id: "account".into(),
            data: vec![1],
            anchor: anchor.clone(),
        }],
        baseline_hash: job.baseline_hash.clone(),
        buffer_id: job.buffer_id.clone(),
        cursor: anchor.cursor,
        history_gap: None,
    };
    let now = Arc::new(xone_observability::now_ms);
    let owner = OwnerScopeStore::new(
        db.clone(),
        FileScopeLimits {
            max_jobs: 16,
            max_account_bytes: 4096,
            max_retained_jobs: 16,
            max_snapshot_bytes: 4 << 20,
            attempt_lease_ms: 60_000,
            max_authority_lease_ms: 60_000,
        },
        now,
        Arc::new(|_| Ok(())),
        None,
    )?;
    {
        let mut locked = db_lock(&db)?;
        let ledger = load_for_update(&locked)?.unwrap_or(Ledger {
            version: 1,
            max_bytes: 4 << 20,
            session: locked.scope_session,
            fence: fence.clone(),
            until: u64::MAX,
            jobs: BTreeMap::new(),
            data: BTreeMap::new(),
            commits: BTreeMap::new(),
            intent: None,
            demands: BTreeMap::new(),
            manifests: BTreeMap::new(),
        });
        if ledger.fence != fence || ledger.session != locked.scope_session {
            return Err(ScopeError::FenceChanged);
        }
        let mut ledger = ledger;
        ledger.jobs.insert(
            job.id.clone(),
            Entry {
                job: job.clone(),
                session: locked.scope_session,
                deadline: u64::MAX,
            },
        );
        let mut batch = WriteBatch::default();
        batch.put(KEY, encoded(&ledger, ledger.max_bytes)?);
        locked.owner_write(batch).map_err(io)?;
    }
    owner.prepare(
        &Cancellation::new(),
        &job,
        publication,
        unit,
    )
}
impl Store {
    pub(crate) fn native_committed_slot(&self) -> xone_domain::Result<u64> {
        Ok(load(self)
            .map_err(|e| err(&e.to_string()))?
            .map(|l| {
                l.commits
                    .values()
                    .map(|c| c.reference.block.number_or_slot)
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0))
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn retained_fence_allows_only_one_generation_successor() {
        let reference = crate::owner_baseline::snapshot(1000).reference;
        let mut fence = Fence {
            chain_key: reference.block.chain_key.clone(),
            chain_identity: "genesis".into(),
            owner: reference.owner_service.clone(),
            assignment: reference.owner_assignment_version,
            generation: reference.online_generation,
            canonical_epoch: reference.canonical_epoch,
            writer_epoch: reference.writer_epoch,
            adapter_version: reference.adapter_set_hash.clone(),
            schema_version: reference.schema_version.to_string(),
        };
        assert!(retained_fence_matches(&reference, &fence, "genesis"));
        fence.generation += 1;
        assert!(retained_fence_matches(&reference, &fence, "genesis"));
        fence.generation += 1;
        assert!(!retained_fence_matches(&reference, &fence, "genesis"));
        for field in 0..8 {
            let mut changed = fence.clone();
            changed.generation = reference.online_generation;
            match field {
                0 => changed.chain_key.push('x'),
                1 => changed.chain_identity = "other-genesis".into(),
                2 => changed.owner.push('x'),
                3 => changed.assignment += 1,
                4 => changed.canonical_epoch += 1,
                5 => changed.writer_epoch += 1,
                6 => changed.adapter_version.push('x'),
                7 => changed.schema_version.push('x'),
                _ => unreachable!(),
            }
            assert!(!retained_fence_matches(&reference, &changed, "genesis"), "field {field}");
        }
    }

    #[test]
    fn retained_scope_child_requires_the_exact_target_and_scope() {
        let parent = crate::owner_baseline::snapshot(1000).reference;
        let mut child = parent.clone();
        child.block.number_or_slot += 2;
        child.block.parent_hash = parent.block.hash.clone();
        child.block.hash = "child".into();
        child.journal_seq += 1;
        child.online_generation += 1;
        assert!(retained_scope_child(&parent, &child, child.block.number_or_slot));
        assert!(!retained_scope_child(&parent, &child, parent.block.number_or_slot + 1));
        child.block.number_or_slot = parent.block.number_or_slot + 1;
        child.scope_hash.push('x');
        assert!(!retained_scope_child(&parent, &child, parent.block.number_or_slot + 1));
    }

    #[test]
    fn retained_attempt_allows_only_active_scope_phases() {
        for phase in [
            ScopePhase::Admitted,
            ScopePhase::LiveBuffering,
            ScopePhase::BaselineAcquiring,
            ScopePhase::Restoring,
            ScopePhase::TailAligning,
        ] {
            assert!(retained_attempt_phase_is_active(phase));
        }
        for phase in [ScopePhase::ScopedReady, ScopePhase::Failed, ScopePhase::HeadFirstRequired] {
            assert!(!retained_attempt_phase_is_active(phase));
        }
    }

    #[test]
    fn synced_ledger_moves_into_the_decode_cache_only_after_a_valid_write() {
        let path = std::env::temp_dir().join(format!(
            "xone-ledger-write-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let owner = OwnerScopeStore::new(
            Arc::new(Mutex::new(Store::open(&path, "chain-parser-rust", 1).unwrap())),
            FileScopeLimits {
                max_jobs: 4,
                max_account_bytes: 10000,
                max_retained_jobs: 4,
                max_snapshot_bytes: 2_000_000,
                attempt_lease_ms: 1000,
                max_authority_lease_ms: 5000,
            },
            Arc::new(|| 1000),
            Arc::new(|_| Ok(())),
            None,
        ).unwrap();
        let fence = Fence {
            chain_key: "solana:localnet".into(),
            chain_identity: "localnet".into(),
            owner: "chain-parser-rust".into(),
            assignment: 1,
            generation: 1,
            canonical_epoch: 1,
            writer_epoch: 1,
            adapter_version: "adapter".into(),
            schema_version: "1".into(),
        };
        owner.begin(fence, 5000).unwrap();
        let mut db = owner.db.lock().unwrap();
        assert!(db.scope_decode.0.lock().unwrap().is_some());
        let mut ledger = load_for_update(&db).unwrap().unwrap();
        ledger.demands.insert("new".into(), vec!["pool".into()]);
        let allocation = ledger.fence.chain_key.as_ptr();
        owner.write(&mut db, ledger).unwrap();
        let saved = load(&db).unwrap().unwrap();
        assert_eq!(saved.fence.chain_key.as_ptr(), allocation);
        let raw = db.db.get(KEY).unwrap().unwrap();
        assert_eq!(serde_json::to_vec(saved.as_ref()).unwrap(), raw);
        let decoded: Ledger = serde_json::from_slice(&raw).unwrap();
        assert_eq!(decoded.demands, saved.demands);

        // Equal-length replacement must supersede even a writer-supplied hit.
        let mut replacement = decoded;
        replacement.until = 4000;
        let changed = serde_json::to_vec(&replacement).unwrap();
        assert_eq!(raw.len(), changed.len());
        db.db.put(KEY, &changed).unwrap();
        let mut invalid = load_for_update(&db).unwrap().unwrap();
        assert_eq!(invalid.until, 4000);
        assert_eq!(saved.until, 5000);
        invalid.version = 2;
        assert_eq!(owner.write(&mut db, invalid), Err(ScopeError::StoreCorrupt));
        assert!(db.scope_decode.0.lock().unwrap().is_none());
        assert_eq!(db.db.get(KEY).unwrap().unwrap(), changed);

        let mut large = load_for_update(&db).unwrap().unwrap();
        large.demands.insert("large".into(), vec!["x".repeat(MAX_DECODE_INPUT_BYTES)]);
        owner.write(&mut db, large).unwrap();
        assert!(db.scope_decode.0.lock().unwrap().is_none());
        let mut staged = load_for_update(&db).unwrap().unwrap();
        staged.demands.clear();
        db.mark_uncertain();
        assert!(owner.write(&mut db, staged).is_err());
        assert!(db.scope_decode.0.lock().unwrap().is_none());
        assert!(matches!(load(&db), Err(ScopeError::StoreClosed)));
        drop(db);
        drop(owner);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn ledger_decode_requires_exact_current_bytes_and_an_open_store() {
        let path = std::env::temp_dir().join(format!(
            "xone-ledger-decode-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let mut db = Store::open(&path, "chain-parser-rust", 1).unwrap();
        let mut row = serde_json::json!({
            "version": 1, "max_bytes": 2000000, "session": db.scope_session, "until": 5000,
            "fence": {
                "chain_key": "solana:localnet", "chain_identity": "localnet",
                "owner": "chain-parser-rust", "assignment": 1, "generation": 1,
                "canonical_epoch": 1, "writer_epoch": 1,
                "adapter_version": "adapter", "schema_version": "1"
            },
            "jobs": {}, "data": {}, "commits": {}, "intent": null
        });
        let save = |value: &serde_json::Value| {
            db.db.put(KEY, serde_json::to_vec(value).unwrap()).unwrap();
        };
        save(&row);
        let first = load(&db).unwrap().unwrap();
        assert!(db.scope_decode.0.lock().unwrap().is_some());
        assert!(Arc::ptr_eq(&first, &load(&db).unwrap().unwrap()));

        // A writer cannot modify a held reader or leak uncommitted edits.
        let mut staged = load_for_update(&db).unwrap().unwrap();
        assert!(db.scope_decode.0.lock().unwrap().is_none());
        staged.demands.insert("new".into(), vec!["pool".into()]);
        assert!(first.demands.is_empty());
        assert!(load(&db).unwrap().unwrap().demands.is_empty());

        // With only the cache remaining, move its allocations into the writer.
        let previous = load(&db).unwrap().unwrap();
        let allocation = previous.fence.chain_key.as_ptr();
        drop(previous);
        let exclusive = load_for_update(&db).unwrap().unwrap();
        assert_eq!(exclusive.fence.chain_key.as_ptr(), allocation);
        assert!(load(&db).unwrap().unwrap().demands.is_empty());

        // Same length, different authority. A hit cannot skip the DB read.
        row["until"] = serde_json::json!(4000);
        save(&row);
        assert_eq!(load(&db).unwrap().unwrap().until, 4000);
        row["version"] = serde_json::json!(2);
        save(&row);
        assert!(matches!(load(&db), Err(ScopeError::StoreCorrupt)));
        row["version"] = serde_json::json!(1);
        row["demands"] = serde_json::json!({"large": ["x".repeat(MAX_DECODE_INPUT_BYTES)]});
        save(&row);
        assert!(load(&db).unwrap().is_some());
        assert!(db.scope_decode.0.lock().unwrap().is_none());
        row["demands"] = serde_json::json!({});
        save(&row);
        assert!(load(&db).unwrap().is_some());
        db.db.delete(KEY).unwrap();
        assert!(load(&db).unwrap().is_none());
        save(&row);
        assert!(load(&db).unwrap().is_some());
        db.mark_uncertain();
        assert!(matches!(load(&db), Err(ScopeError::StoreClosed)));
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn archive_handoff_detaches_active_references_durably_until_verified() {
        let path = std::env::temp_dir().join(format!(
            "xone-archive-handoff-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),
        ));
        let mut snapshot = crate::owner_baseline::snapshot(1000);
        let r = &snapshot.reference;
        let mut db = Store::open(&path, &r.owner_service, r.owner_assignment_version).unwrap();
        let fence = Fence {
            chain_key: r.block.chain_key.clone(),
            chain_identity: "localnet".into(),
            owner: r.owner_service.clone(),
            assignment: r.owner_assignment_version,
            generation: r.online_generation,
            canonical_epoch: r.canonical_epoch,
            writer_epoch: r.writer_epoch,
            adapter_version: r.adapter_set_hash.clone(),
            schema_version: r.schema_version.to_string(),
        };
        let reference = NativeManifestRef {
            filename: "previous-99-99.json".into(),
            blockhash: "previous-bank".into(),
            sha256: "1".repeat(64),
            bytes: 10,
            pool_ids: Vec::new(),
            load_pool_ids: Vec::new(),
            catalog_identity: String::new(),
            scope_transition: None,
        };
        let mut ledger = Ledger {
            version: 1,
            max_bytes: 1_000_000,
            session: db.scope_session,
            fence: fence.clone(),
            until: 5000,
            jobs: BTreeMap::new(),
            data: BTreeMap::new(),
            commits: BTreeMap::new(),
            intent: None,
            demands: BTreeMap::new(),
            manifests: BTreeMap::from([(reference.filename.clone(), reference.clone())]),
        };
        for (hash, phase) in [
            (reference.blockhash.as_str(), ScopePhase::Failed),
            ("live-bank", ScopePhase::Restoring),
            ("pending-publish-bank", ScopePhase::Failed),
        ] {
            let mut job = ScopeJob {
                id: String::new(),
                fence: fence.clone(),
                anchor: ScopeAnchor {
                    height: 99,
                    hash: hash.into(),
                    timestamp_ms: 1000,
                    cursor: 1,
                },
                pool_ids: vec!["pool".into()],
                budget: ScopeLimits {
                    max_jobs: 10,
                    max_account_bytes: 10000,
                    max_tail_events: 10,
                    max_tail_bytes: 10000,
                    max_tail_age_ms: 5000,
                    max_baseline_age_ms: 5000,
                    shard_accounts: 1,
                },
                history_after: 0,
                dependencies: vec![ScopeDependency {
                    id: "account".into(),
                    max_bytes: 100,
                }],
                reserved_bytes: 100,
                phase,
                attempt: 1,
                buffer_id: format!("{hash}/1"),
                baseline_hash: "0".repeat(64),
                cursor: 1,
                restored_accounts: 1,
                failure: String::new(),
                history_gap: None,
            };
            job.id = scope_job_id(&job);
            if hash == "pending-publish-bank" {
                ledger.intent = Some(Intent {
                    job_id: job.id.clone(),
                    attempt: job.attempt,
                    session: db.scope_session,
                    unit_hash: "0".repeat(64),
                    publication: Publication {
                        fence: job.fence.clone(),
                        anchor: job.anchor.clone(),
                        pool_ids: job.pool_ids.clone(),
                        dependencies: job.dependencies.clone(),
                        accounts: Vec::new(),
                        baseline_hash: job.baseline_hash.clone(),
                        buffer_id: job.buffer_id.clone(),
                        cursor: job.cursor,
                        history_gap: None,
                    },
                });
            }
            ledger.jobs.insert(
                job.id.clone(),
                Entry {
                    job,
                    session: db.scope_session,
                    deadline: 5000,
                },
            );
        }
        let receipt = StoredWalCommit {
            reference: r.clone(),
            proof: OnlineScopeCommit {
                job_id: "scope".into(),
                fence,
                cursor: 2,
                commit_id: "owner-commit".into(),
            },
        };
        snapshot.source = serde_json::json!({
            "version": 1, "kind": "Yellowstone", "source_id": "public", "session_id": "last",
            "proto_commit": "tested", "bank_id": 100, "wal_generation": 1, "wal_cursor": 2,
            "wal_record_sha256": "2".repeat(64), "manifest_sha256": "3".repeat(64),
            "catalog_revision": 1, "catalog_identity": "4".repeat(64)
        }).to_string();
        db.publish_baseline(snapshot).unwrap();
        let mut batch = WriteBatch::default();
        batch.put(KEY, encoded(&ledger, ledger.max_bytes).unwrap());
        batch.put(NATIVE_WAL_CHECKPOINT_KEY, serde_json::to_vec(&receipt).unwrap());
        db.owner_write(batch).unwrap();

        assert_eq!(db.defer_archive_handoff(0).unwrap_err().0, "WAL_ARCHIVE_HANDOFF_LIMIT");
        assert_eq!(db.active_manifest_refs().unwrap(), [reference.clone()]);
        let (protected, _) = db
            .native_reclamation_state(&receipt.reference.block.chain_key, None, "localnet")
            .unwrap();
        assert!(protected.contains(&reference.blockhash));
        assert_eq!(db.defer_archive_handoff(1).unwrap(), 1);
        db.reopen().unwrap();
        assert!(db.active_manifest_refs().unwrap().is_empty());
        assert_eq!(db.defer_archive_handoff(1).unwrap(), 1);
        assert!(db.protected_manifest_hashes().unwrap().contains(&reference.blockhash));
        let (protected, watermark) = db
            .native_reclamation_state(
                &receipt.reference.block.chain_key,
                Some(receipt.reference.writer_epoch),
                "localnet",
            )
            .unwrap();
        assert!(protected.contains(&reference.blockhash));
        assert!(protected.contains(&receipt.reference.block.hash));
        assert!(protected.contains("live-bank"));
        assert!(protected.contains("pending-publish-bank"));
        let watermark = watermark.unwrap();
        assert_eq!(watermark.reference, receipt.reference);
        assert_eq!(watermark.source_id, "public");
        let (standby, watermark) = db
            .native_reclamation_state(&receipt.reference.block.chain_key, None, "localnet")
            .unwrap();
        assert_eq!(standby, protected);
        assert!(watermark.is_none());
        assert!(matches!(
            db.native_reclamation_state(
                &receipt.reference.block.chain_key,
                Some(receipt.reference.writer_epoch),
                "other-genesis",
            ),
            Err(error) if error.0 == "SCOPE_WAL_CHECKPOINT_BINDING"
        ));
        assert!(matches!(
            db.native_reclamation_state("solana:wrong-chain", None, "localnet"),
            Err(error) if error.0 == "SOURCE_RECLAMATION_OWNER_BINDING"
        ));
        assert_eq!(db.archive_handoffs().unwrap()["last-2"].refs, [reference.clone()]);
        assert!(db.finish_archive_handoff("last-2", "unrelated-commit").is_err());
        db.finish_archive_handoff("last-2", "owner-commit").unwrap();
        db.reopen().unwrap();
        assert!(db.archive_handoffs().unwrap().is_empty());
        assert!(db.protected_manifest_hashes().unwrap().contains(&reference.blockhash));
        let (after_archive, _) = db
            .native_reclamation_state(&receipt.reference.block.chain_key, None, "localnet")
            .unwrap();
        assert!(!after_archive.contains(&reference.blockhash));
        assert!(after_archive.contains("live-bank"));
        assert!(after_archive.contains("pending-publish-bank"));
        let prior = db.persisted_snapshot().unwrap().unwrap();
        db.revoke_local(prior).unwrap();
        let (revoked, watermark) = db
            .native_reclamation_state(
                &receipt.reference.block.chain_key,
                Some(receipt.reference.writer_epoch),
                "localnet",
            )
            .unwrap();
        assert!(revoked.contains(&receipt.reference.block.hash));
        assert!(watermark.is_none());
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn scope_account_payload_reads_legacy_arrays_and_writes_base64() {
        let mut stored = serde_json::json!({
            "id": "account",
            "data": [0, 1, 255],
            "anchor": {"height": 1, "hash": "block", "timestamp_ms": 2, "cursor": 3},
        });
        let old: ScopeAccount = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(old.data, [0, 1, 255]);
        let compact = serde_json::to_value(&old).unwrap();
        assert_eq!(compact["data"], "AAH/");
        let new: ScopeAccount = serde_json::from_value(compact).unwrap();
        assert_eq!(new.data, old.data);
        for malformed in [serde_json::json!([256]), serde_json::json!("^")] {
            stored["data"] = malformed;
            assert!(serde_json::from_value::<ScopeAccount>(stored.clone()).is_err());
        }
    }

    #[test]
    fn byte_and_row_gc_preserve_current_prepared_active_and_intent() {
        let path = std::env::temp_dir().join(format!(
            "xone-ledger-gc-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut db = Store::open(&path, "chain-parser-rust", 1).unwrap();
        let snapshot = crate::owner_baseline::snapshot(1000);
        db.publish_baseline(snapshot.clone()).unwrap();
        let mut next = snapshot.clone();
        next.reference.online_generation += 1;
        next.reference.journal_seq += 1;
        let prepared = Unit {
            kind: "ONLINE_BASELINE_COMMIT".into(),
            snapshot: next.clone(),
            normalized_facts: None,
        };
        db.prepare(&prepared).unwrap();
        let r = &snapshot.reference;
        let fence = Fence {
            chain_key: r.block.chain_key.clone(),
            chain_identity: "localnet".into(),
            owner: r.owner_service.clone(),
            assignment: r.owner_assignment_version,
            generation: r.online_generation,
            canonical_epoch: r.canonical_epoch,
            writer_epoch: r.writer_epoch,
            adapter_version: r.adapter_set_hash.clone(),
            schema_version: r.schema_version.to_string(),
        };
        let policy = ScopeLimits {
            max_jobs: 10,
            max_account_bytes: 10000,
            max_tail_events: 10,
            max_tail_bytes: 10000,
            max_tail_age_ms: 5000,
            max_baseline_age_ms: 5000,
            shard_accounts: 1,
        };
        let mut l = Ledger {
            version: 1,
            max_bytes: 1_000_000,
            session: db.scope_session,
            fence: fence.clone(),
            until: 5000,
            jobs: BTreeMap::new(),
            data: BTreeMap::new(),
            commits: BTreeMap::new(),
            intent: None,
            demands: BTreeMap::new(),
            manifests: BTreeMap::new(),
        };
        for (name, phase, reference) in [
            (
                "current",
                ScopePhase::ScopedReady,
                snapshot.reference.clone(),
            ),
            ("prepared", ScopePhase::ScopedReady, next.reference.clone()),
            ("active", ScopePhase::Restoring, r.clone()),
            ("intent", ScopePhase::Failed, r.clone()),
            ("retired", ScopePhase::ScopedReady, r.clone()),
        ] {
            let job = ScopeJob {
                id: name.into(),
                fence: fence.clone(),
                anchor: ScopeAnchor {
                    height: r.block.number_or_slot,
                    hash: r.block.hash.clone(),
                    timestamp_ms: 1000,
                    cursor: 1,
                },
                pool_ids: vec!["pool".into()],
                budget: policy.clone(),
                history_after: 0,
                dependencies: vec![ScopeDependency {
                    id: "account".into(),
                    max_bytes: 100,
                }],
                reserved_bytes: 100,
                phase,
                attempt: 1,
                buffer_id: "buffer".into(),
                baseline_hash: "0".repeat(64),
                cursor: 1,
                restored_accounts: 1,
                failure: String::new(),
                history_gap: None,
            };
            let publication = Publication {
                fence: fence.clone(),
                anchor: job.anchor.clone(),
                pool_ids: job.pool_ids.clone(),
                dependencies: job.dependencies.clone(),
                accounts: vec![],
                baseline_hash: job.baseline_hash.clone(),
                buffer_id: job.buffer_id.clone(),
                cursor: 1,
                history_gap: None,
            };
            l.jobs.insert(
                name.into(),
                Entry {
                    job,
                    session: db.scope_session,
                    deadline: 5000,
                },
            );
            l.data.insert(name.into(), publication.clone());
            if name == "current" || name == "prepared" {
                l.commits.insert(
                    name.into(),
                    Commit {
                        proof: OnlineScopeCommit {
                            job_id: name.into(),
                            fence: fence.clone(),
                            cursor: 1,
                            commit_id: "0".repeat(64),
                        },
                        attempt: 1,
                        session: db.scope_session,
                        unit_hash: "0".repeat(64),
                        reference,
                    },
                );
            }
            if name == "intent" {
                l.intent = Some(Intent {
                    job_id: name.into(),
                    attempt: 1,
                    session: db.scope_session,
                    unit_hash: "0".repeat(64),
                    publication,
                });
            }
        }
        let mut limits = FileScopeLimits {
            max_jobs: 4,
            max_account_bytes: 10000,
            max_retained_jobs: 4,
            max_snapshot_bytes: 1_000_000,
            attempt_lease_ms: 1000,
            max_authority_lease_ms: 5000,
        };
        let prepared = db.prepared().unwrap();
        let prepared_ref = prepared.as_ref().map(|u| &u.snapshot.reference);
        trim_ledger(&db, &mut l, &limits, None, prepared_ref).unwrap();
        assert_eq!(l.jobs.len(), 4);
        for id in ["current", "prepared", "active", "intent"] {
            assert!(l.jobs.contains_key(id));
            assert!(l.data.contains_key(id));
        }
        assert!(!l.data.contains_key("retired"));
        assert!(l.commits.contains_key("current") && l.commits.contains_key("prepared"));
        limits.max_retained_jobs = 3;
        assert!(
            matches!(
                trim_ledger(&db, &mut l, &limits, None, prepared_ref),
                Err(ScopeError::Budget)
            ),
            "protected authority cannot be removed to make a quota pass"
        );
        assert_eq!(l.jobs.len(), 4);
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[cfg(test)]
mod after_apply_baseline_tests {
    use super::*;

    fn fence_for(reference: &SnapshotRef) -> Fence {
        Fence {
            chain_key: reference.block.chain_key.clone(),
            chain_identity: "localnet".into(),
            owner: reference.owner_service.clone(),
            assignment: reference.owner_assignment_version,
            generation: reference.online_generation,
            canonical_epoch: reference.canonical_epoch,
            writer_epoch: reference.writer_epoch,
            adapter_version: reference.adapter_set_hash.clone(),
            schema_version: reference.schema_version.to_string(),
        }
    }

    fn install_ready_job(db: &mut Store, snapshot: &Snapshot, session: u64, timestamp_ms: u64) {
        let fence = fence_for(&snapshot.reference);
        let budget = ScopeLimits {
            max_jobs: 1,
            max_account_bytes: 1024,
            max_tail_events: 1,
            max_tail_bytes: 1024,
            max_tail_age_ms: 1,
            max_baseline_age_ms: 1,
            shard_accounts: 1,
        };
        let mut job = ScopeJob {
            id: String::new(),
            fence: fence.clone(),
            anchor: ScopeAnchor {
                height: snapshot.reference.block.number_or_slot,
                hash: snapshot.reference.block.hash.clone(),
                timestamp_ms,
                cursor: 1,
            },
            pool_ids: vec![snapshot.pools[0].pool_id.clone()],
            budget,
            history_after: 0,
            dependencies: vec![ScopeDependency {
                id: "account".into(),
                max_bytes: 1,
            }],
            reserved_bytes: 1,
            phase: ScopePhase::ScopedReady,
            attempt: 1,
            buffer_id: "buffer".into(),
            baseline_hash: "0".repeat(64),
            cursor: 1,
            restored_accounts: 1,
            failure: String::new(),
            history_gap: None,
        };
        job.id = scope_job_id(&job);
        let ledger = Ledger {
            version: 1,
            max_bytes: 1_000_000,
            session: db.scope_session,
            fence,
            until: u64::MAX,
            jobs: BTreeMap::from([(
                job.id.clone(),
                Entry {
                    job,
                    session,
                    deadline: u64::MAX,
                },
            )]),
            data: BTreeMap::new(),
            commits: BTreeMap::new(),
            intent: None,
            demands: BTreeMap::new(),
            manifests: BTreeMap::new(),
        };
        let mut batch = WriteBatch::default();
        batch.put(KEY, encoded(&ledger, ledger.max_bytes).unwrap());
        db.owner_write(batch).unwrap();
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "solana-after-apply-{name}-{}-{}",
            std::process::id(),
            xone_observability::now_ms()
        ))
    }

    #[test]
    fn baseline_without_ledger_remains_live() {
        let path = temp_path("no-ledger");
        let db = Store::open(&path, "chain-parser-rust", 1).unwrap();
        let snapshot = crate::owner_baseline::snapshot(xone_observability::now_ms());
        assert_eq!(after_apply(&db, &snapshot, "ONLINE_BASELINE_COMMIT").unwrap(), true);
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn baseline_with_old_scope_session_closes_current() {
        let path = temp_path("old-session");
        let mut db = Store::open(&path, "chain-parser-rust", 1).unwrap();
        let snapshot = crate::owner_baseline::snapshot(xone_observability::now_ms());
        let old_session = db.scope_session.saturating_sub(1);
        install_ready_job(
            &mut db,
            &snapshot,
            old_session,
            snapshot.reference.block.timestamp_ms,
        );
        db.publish_baseline(snapshot).unwrap();
        assert!(db.current().is_none());
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn expired_baseline_scope_closes_current_with_error() {
        let path = temp_path("expired");
        let mut db = Store::open(&path, "chain-parser-rust", 1).unwrap();
        let snapshot = crate::owner_baseline::snapshot(1);
        let session = db.scope_session;
        install_ready_job(&mut db, &snapshot, session, 1);
        assert!(db.publish_baseline(snapshot).is_err());
        assert!(db.current().is_none());
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }
}
