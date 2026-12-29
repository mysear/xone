mod liquidity_transition;
mod protocol_view;
#[cfg(test)]
mod publication_tests;
mod retention;
pub use protocol_view::ProtocolQuoteView;
pub use retention::{QuoteViewBudget, QuoteViewStats};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
};
use xone_domain::{
    err, hash, Gap, HistoryGapArchiveRef, Pool, Record, Result, Snapshot, SnapshotRef,
};
use xone_routing::Graph;

/// A graph version is local to one replica policy. The snapshot digest
/// remains portable across routers, while a quote is identified by both
/// that digest and the policy of its direction.
#[derive(Debug, Eq, PartialEq, serde::Serialize)]
pub struct QuotePolicy {
    pub exact_in_engine: &'static str,
    pub exact_out_engine: &'static str,
    pub economic_policy_hash: String,
    pub search_policy_hash: String,
}

#[derive(Clone, Debug)]
pub struct QuoteView {
    pub reference: SnapshotRef,
    pub pools: Arc<Vec<Pool>>,
    validated: xone_domain::ValidatedScope,
    pub graph: Arc<Graph>,
    pub graph_version: u64,
    pub view_id: String,
    policy: Option<Arc<QuotePolicy>>,
    pub source: String,
    pub history_gaps: Vec<Gap>,
    pub history_gap_archive: Option<HistoryGapArchiveRef>,
    pub protocol_views: BTreeMap<String, ProtocolQuoteView>,
    valid: Arc<AtomicBool>,
    journal_conflict: Arc<AtomicBool>,
    estimated: retention::ViewSize,
}
/// A reader can release its view budget while retaining proof of a continuous
/// journal lineage. This holds no pools, graph or readable snapshot.
pub struct WriterContinuity {
    valid: Arc<AtomicBool>,
    writer_epoch: u64,
    journal_seq: u64,
    height: u64,
}

impl WriterContinuity {
    pub fn continues_to(&self, current: &QuoteView) -> bool {
        current.reference.writer_epoch > self.writer_epoch
            && current.reference.journal_seq > self.journal_seq
            && current.reference.block.number_or_slot > self.height
            && Arc::ptr_eq(&current.valid, &self.valid)
            && current.is_valid()
    }
}

impl QuoteView {
    /// A checkpoint inspection without router configuration is state only.
    pub fn policy(&self) -> Option<&QuotePolicy> {
        self.policy.as_deref()
    }

    fn fence_journal_conflict(&self) {
        self.journal_conflict.store(true, Ordering::Release);
        self.valid.store(false, Ordering::Release);
    }

    pub fn is_valid(&self) -> bool {
        self.valid.load(Ordering::Acquire)
    }

    /// Only checked, continuous journal commits inherit the same revocation
    /// flag. Matching scope and a larger writer epoch alone prove no ancestry.
    pub fn continues_after_writer_change(&self, previous: &Self) -> bool {
        previous.writer_continuity().continues_to(self)
    }

    pub fn writer_continuity(&self) -> WriterContinuity {
        WriterContinuity {
            valid: self.valid.clone(),
            writer_epoch: self.reference.writer_epoch,
            journal_seq: self.reference.journal_seq,
            height: self.reference.block.number_or_slot,
        }
    }

    pub fn protocol_bindings<'a>(
        &self,
        pool_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<String, String>> {
        if !self.is_valid() {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        let mut bindings = BTreeMap::new();
        for id in pool_ids {
            let p = self
                .graph
                .pool_position(id)
                .and_then(|index| self.pools.get(index))
                .filter(|pool| pool.pool_id == id && pool.chain_key == self.reference.block.chain_key)
                .ok_or_else(|| err("MISSING_POOL"))?;
            let key = format!("{}@{}", p.protocol, p.adapter_version);
            let view = self
                .protocol_views
                .get(&key)
                .ok_or_else(|| err("PROTOCOL_VIEW_MISSING"))?;
            if !view.is_valid()
                || view.parent_view_id != self.view_id
                || view.snapshot_ref != self.reference
                // partition sorts by pool ID before filtering disabled pools.
                || view
                    .available_pool_ids
                    .binary_search_by(|available| available.as_str().cmp(id))
                    .is_err()
            {
                return Err(err("QUOTE_STATE_CHANGED"));
            }
            bindings.insert(key, view.view_id.clone());
        }
        Ok(bindings)
    }
}
struct Owner {
    service: String,
    assignment: u64,
    // Serialize writers (including suspension) per chain. Readers never
    // acquire this lock. Lock order: publisher, views, reorgs.
    publisher: Mutex<Publisher>,
    #[cfg(test)]
    on_build: Option<Box<dyn Fn() -> Result<()> + Send + Sync>>,
}

#[derive(Default)]
struct Publisher {
    pending: Option<RecoveryFloor>,
    // The checkpoint carries the pool bank, but not the journal kind or
    // normalized facts. Remember the binding for this cursor across local
    // suspensions without retaining a revoked QuoteView.
    applied_fact_digest: Option<String>,
}

// The latest observed supersession is a lower bound on recovery, never a
// committed cursor. Retain its binding without pinning a failed pool bank.
struct RecoveryFloor {
    reference: SnapshotRef,
    digest: String,
}

fn scope_changed(old: &SnapshotRef, next: &SnapshotRef) -> bool {
    old.scope_hash != next.scope_hash || old.adapter_set_hash != next.adapter_set_hash
}

impl RecoveryFloor {
    fn revoke(
        pending: &mut Option<Self>,
        old: Option<&Arc<QuoteView>>,
        snapshot: &Snapshot,
    ) -> Result<()> {
        if let Some(old) = old {
            old.valid.store(false, Ordering::Release);
        }
        if pending
            .as_ref()
            .is_none_or(|floor| floor.reference != snapshot.reference)
        {
            *pending = Some(Self {
                reference: snapshot.reference.clone(),
                digest: Self::digest(snapshot)?,
            });
        }
        Ok(())
    }

    fn digest(snapshot: &Snapshot) -> Result<String> {
        // As with a committed duplicate, a local source label or unarchived
        // gap refresh may change without changing the canonical pool bank.
        hash(&(
            &snapshot.pools,
            &snapshot.history_gap_archive,
            snapshot
                .history_gap_archive
                .as_ref()
                .map(|_| &snapshot.history_gaps),
        ))
    }

    fn check(&self, snapshot: &Snapshot) -> Result<()> {
        let next = &snapshot.reference;
        let floor = &self.reference;
        if next.canonical_epoch < floor.canonical_epoch
            || next.online_generation < floor.online_generation
            || next.writer_epoch < floor.writer_epoch
            || next.journal_seq < floor.journal_seq
            || (next.online_generation == floor.online_generation && scope_changed(floor, next))
        {
            return Err(err("STALE_BASELINE"));
        }
        if next.journal_seq == floor.journal_seq
            && (next != floor || Self::digest(snapshot)? != self.digest)
        {
            return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
        }
        Ok(())
    }
}

enum PayloadSource {
    ExternalRecord,
    JournalUnit,
    SolanaBlock(JournalMetadata),
    BscBlock(String),
}

struct JournalMetadata {
    source: String,
    history_gaps: Vec<Gap>,
    history_gap_archive: Option<HistoryGapArchiveRef>,
}

impl JournalMetadata {
    fn check_solana(&self, old: &QuoteView, duplicate: bool) -> Result<()> {
        if self.history_gaps != old.history_gaps
            || self.history_gap_archive != old.history_gap_archive
        {
            return Err(err("SOLANA_BLOCK_HISTORY_MISMATCH"));
        }
        // Only replaying the same commit can repeat its Bank evidence.
        if self.source.trim().is_empty() || (self.source == old.source) != duplicate {
            return Err(err("SOLANA_BLOCK_SOURCE_MISMATCH"));
        }
        Ok(())
    }
}

fn is_parlia_evidence(source: &str) -> bool {
    // The Go owner's evm:56 archive binds each Parlia window in this field.
    #[derive(serde::Deserialize)]
    struct Evidence<'a> {
        kind: &'a str,
    }
    serde_json::from_str::<Evidence<'_>>(source)
        .is_ok_and(|evidence| evidence.kind == "parlia-owner-evidence-v1")
}

#[derive(Default)]
pub struct Replica {
    owners: BTreeMap<String, Owner>,
    policy: Option<Arc<QuotePolicy>>,
    views: RwLock<BTreeMap<String, Arc<QuoteView>>>,
    reorgs: RwLock<BTreeMap<String, Arc<Record>>>,
    budget: QuoteViewBudget,
    retained: Mutex<retention::Retained>,
}
/// One private replay head. No views or quote handles can escape staging.
pub struct SuspendedJournal {
    origin: std::sync::Weak<QuoteView>,
    staged: Replica,
    chain: String,
}
impl SuspendedJournal {
    pub fn resumes(&self, old: &Arc<QuoteView>) -> bool {
        !old.is_valid() && self.origin.ptr_eq(&Arc::downgrade(old))
    }
    pub fn cursor(&self) -> Result<u64> {
        self.staged.last_reference(&self.chain)?
            .map(|r| r.journal_seq)
            .ok_or_else(|| err("BASELINE_REQUIRED"))
    }
    pub fn apply(&self, record: Record) -> Result<()> {
        if record.reference.block.chain_key != self.chain {
            return Err(err("STATE_SOURCE_WRONG_CHAIN"));
        }
        self.staged.apply(record)
    }
}
impl Replica {
    pub fn new(owners: Vec<(String, String, u64)>) -> Self {
        Self::with_quote_view_budget(owners, QuoteViewBudget::default())
    }
    pub fn with_quote_view_budget(
        owners: Vec<(String, String, u64)>,
        budget: QuoteViewBudget,
    ) -> Self {
        Self::create(owners, budget, None)
    }
    pub fn with_quote_policy(
        owners: Vec<(String, String, u64)>,
        budget: QuoteViewBudget,
        policy: Arc<QuotePolicy>,
    ) -> Self {
        Self::create(owners, budget, Some(policy))
    }
    fn create(
        owners: Vec<(String, String, u64)>,
        budget: QuoteViewBudget,
        policy: Option<Arc<QuotePolicy>>,
    ) -> Self {
        Self {
            policy,
            owners: owners
                .into_iter()
                .map(|(chain, service, assignment)| {
                    (
                        chain,
                        Owner {
                            service,
                            assignment,
                            publisher: Mutex::default(),
                            #[cfg(test)]
                            on_build: None,
                        },
                    )
                })
                .collect(),
            views: RwLock::new(BTreeMap::new()),
            reorgs: RwLock::new(BTreeMap::new()),
            budget,
            retained: Mutex::default(),
        }
    }
    fn validate_scope(
        owner: &Owner,
        reference: &SnapshotRef,
        pools: &[Pool],
        previous: Option<&Arc<QuoteView>>,
    ) -> Result<xone_domain::ValidatedScope> {
        let prior = previous.filter(|old| old.is_valid()).map(|old| &old.validated);
        Snapshot::validated_scope(reference, pools, &owner.service, owner.assignment, prior)
    }
    fn head(&self, chain: &str) -> Result<Option<Arc<QuoteView>>> {
        Ok(self
            .views
            .read()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .get(chain)
            .cloned())
    }
    fn barrier(&self, chain: &str) -> Result<Option<Arc<Record>>> {
        Ok(self
            .reorgs
            .read()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .get(chain)
            .cloned())
    }
    /// Caller holds this chain's publisher until its fully staged view and
    /// replay cursor become visible together. Retire old allocations unlocked.
    fn publish(&self, next: Arc<QuoteView>, invalidate: bool) -> Result<()> {
        let chain = next.reference.block.chain_key.clone();
        let mut views = self.views.write().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let mut reorgs = self
            .reorgs
            .write()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        let barrier = reorgs.remove(&chain);
        let retired = views.insert(chain, next);
        if let Some(old) = retired.as_ref().filter(|_| invalidate) {
            old.valid.store(false, Ordering::Release);
        }
        drop(reorgs);
        drop(views);
        drop((retired, barrier));
        Ok(())
    }
    fn begin_barrier(&self, old: &QuoteView, r: Record) -> Result<()> {
        let chain = r.reference.block.chain_key.clone();
        let record = Arc::new(r);
        let _views = self.views.write().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let mut reorgs = self
            .reorgs
            .write()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        old.valid.store(false, Ordering::Release);
        reorgs.insert(chain, record);
        Ok(())
    }
    /// Metadata only: the latest committed bank may be revoked or have no
    /// searchable edges. Quote/execution consumers must continue to use view().
    pub fn diagnostic_view(&self, chain: &str) -> Result<Arc<QuoteView>> {
        self.head(chain)?.ok_or_else(|| err("CHAIN_NOT_READY"))
    }
    pub fn view(&self, chain: &str) -> Result<Arc<QuoteView>> {
        let views = self.views.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let v = views.get(chain).ok_or_else(|| err("CHAIN_NOT_READY"))?;
        if !v.is_valid() || v.graph.adjacency.is_empty() {
            return Err(err("CHAIN_NOT_READY"));
        }
        Ok(v.clone())
    }
    /// Resolve the ID against one cut of the published banks. A revoked bank
    /// still counts for ambiguity, but can never supply the returned state.
    /// A staged reorg record is not a published bank.
    pub fn pool_view(
        &self,
        chain: Option<&str>,
        pool_id: &str,
    ) -> Result<(Arc<QuoteView>, usize)> {
        self.pool_view_if(chain, pool_id, |_| true)
    }
    /// Apply visibility to the same banks used for disambiguation. A hidden
    /// chain must not affect a lookup that omits the chain key.
    pub fn pool_view_if(
        &self,
        chain: Option<&str>,
        pool_id: &str,
        visible: impl Fn(&QuoteView) -> bool,
    ) -> Result<(Arc<QuoteView>, usize)> {
        let views = self.views.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let (view, position) = if let Some(chain) = chain {
            if !self.owners.contains_key(chain) {
                return Err(err("CHAIN_NOT_FOUND"));
            }
            let view = views.get(chain).ok_or_else(|| err("CHAIN_NOT_READY"))?;
            if !visible(view) {
                return Err(err("TENANT_POLICY_DENIED"));
            }
            (view, view.graph.pool_position(pool_id))
        } else {
            let mut matches = views.values().filter(|v| visible(v)).filter_map(|v| {
                v.graph.pool_position(pool_id).map(|i| (v, Some(i)))
            });
            let found = matches.next().ok_or_else(|| err("POOL_NOT_FOUND"))?;
            if matches.next().is_some() {
                return Err(err("POOL_ID_AMBIGUOUS"));
            }
            found
        };
        if !view.is_valid() || view.graph.adjacency.is_empty() {
            return Err(err("CHAIN_NOT_READY"));
        }
        let position = position.ok_or_else(|| err("POOL_NOT_FOUND"))?;
        Ok((view.clone(), position))
    }
    /// Last completely applied journal reference, including a non-ready barrier.
    /// This is a replay cursor, never proof that a quote scope is ready.
    pub fn last_reference(&self, chain: &str) -> Result<Option<SnapshotRef>> {
        let views = self.views.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let reorgs = self.reorgs.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        Ok(reorgs
            .get(chain)
            .map(|r| r.reference.clone())
            .or_else(|| views.get(chain).map(|v| v.reference.clone())))
    }
    pub fn reorg_pending(&self, chain: &str) -> Result<bool> {
        Ok(self
            .reorgs
            .read()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .contains_key(chain))
    }
    pub fn chains(&self) -> Vec<String> {
        self.owners.keys().cloned().collect()
    }
    pub fn suspend(&self, chain: &str) {
        let Some(owner) = self.owners.get(chain) else {
            return;
        };
        // A suspended source cannot be reactivated by an in-flight writer.
        let _publisher = owner.publisher.lock().unwrap_or_else(|e| e.into_inner());
        if let Ok(views) = self.views.read() {
            if let Some(v) = views.get(chain) {
                v.valid.store(false, Ordering::Release);
            }
        }
    }
    pub fn install_baseline(&self, s: Snapshot) -> Result<()> {
        self.install(s, false, None)
    }
    /// A complete owner-issued checkpoint may restore a local replica within the same generation.
    /// This does not allocate a generation; the caller must bind the snapshot to its committed cursor.
    pub fn restore_owner_checkpoint(&self, s: Snapshot) -> Result<()> {
        self.install(s, true, None)
    }
    pub fn begin_owner_journal(&self, chain: &str) -> Result<SuspendedJournal> {
        let owner = self.owners.get(chain).ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let publisher = owner.publisher.lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let old = self.diagnostic_view(chain)?;
        if old.is_valid() || self.reorg_pending(chain)? {
            return Err(err("REANCHOR_REQUIRED"));
        }
        let staged = Self::create(
            vec![(chain.to_owned(), owner.service.clone(), owner.assignment)],
            self.budget,
            self.policy.clone(),
        );
        let mut seed = (*old).clone();
        seed.valid = Arc::new(AtomicBool::new(true));
        seed.journal_conflict = Arc::new(AtomicBool::new(false));
        staged.publish(Arc::new(seed), false)?;
        staged.owners[chain].publisher.lock().map_err(|_| err("STATE_LOCK_POISONED"))?
            .applied_fact_digest = publisher.applied_fact_digest.clone();
        Ok(SuspendedJournal {
            origin: Arc::downgrade(&old),
            staged,
            chain: chain.to_owned(),
        })
    }
    pub fn restore_owner_journal(&self, s: Snapshot, replay: SuspendedJournal) -> Result<()> {
        self.install(s, true, Some(replay))
    }
    fn install(&self, s: Snapshot, checkpoint: bool, replay: Option<SuspendedJournal>) -> Result<()> {
        if let Some(archive) = &s.history_gap_archive {
            archive.validate(&s.reference.block.chain_key)?;
        }
        let chain = &s.reference.block.chain_key;
        let owner = self.owners.get(chain).ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        // Keep the predecessor stable during validation. As before, malformed
        // input takes precedence over publisher and head lock errors.
        let writer = owner.publisher.lock();
        let head = self.head(chain);
        let validated = Self::validate_scope(
            owner, &s.reference, &s.pools, head.as_ref().ok().and_then(Option::as_ref),
        )?;
        let mut publisher = writer.map_err(|_| err("STATE_LOCK_POISONED"))?;
        if let Some(floor) = publisher.pending.as_ref() {
            floor.check(&s)?;
        }
        if let Some(begin) = self.barrier(chain)? {
            if s.reference.online_generation <= begin.reference.online_generation
                || s.reference.journal_seq <= begin.reference.journal_seq
                || s.reference.canonical_epoch < begin.reference.canonical_epoch
                || s.reference.writer_epoch < begin.reference.writer_epoch
            {
                return Err(err("REORG_IN_PROGRESS"));
            }
        }
        let head = head?;
        let previous = head.as_ref();
        if let Some(old) = previous {
            if old.reference.journal_seq == s.reference.journal_seq
                && old.journal_conflict.load(Ordering::Acquire)
            {
                return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
            }
            if old.reference.journal_seq == s.reference.journal_seq
                && (old.reference != s.reference
                    || *old.pools != s.pools
                    || old.history_gap_archive != s.history_gap_archive
                    || (s.history_gap_archive.is_some() && old.history_gaps != s.history_gaps))
            {
                old.fence_journal_conflict();
                return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
            }
            if old.reference == s.reference && (!checkpoint || old.is_valid()) {
                if !old.is_valid() {
                    return Err(err("REANCHOR_REQUIRED"));
                }
                if checkpoint && (old.history_gaps != s.history_gaps || old.source != s.source) {
                    let mut refreshed = (**old).clone();
                    refreshed.history_gaps = s.history_gaps;
                    refreshed.source = s.source;
                    let next = refreshed.shared(previous)?;
                    return self.publish(next, false);
                }
                return Ok(());
            }
            if (!checkpoint && s.reference.online_generation <= old.reference.online_generation
                || checkpoint && s.reference.online_generation < old.reference.online_generation)
                || (s.reference.online_generation == old.reference.online_generation
                    && scope_changed(&old.reference, &s.reference))
                || s.reference.canonical_epoch < old.reference.canonical_epoch
                || s.reference.writer_epoch < old.reference.writer_epoch
                || (!checkpoint && s.reference.journal_seq <= old.reference.journal_seq
                    || checkpoint && s.reference.journal_seq < old.reference.journal_seq)
            {
                return Err(err("STALE_BASELINE"));
            }
            if old.history_gap_archive.as_ref().is_some_and(|previous| {
                s.history_gap_archive.as_ref().is_none_or(|next| {
                    next.through < previous.through
                        || (next.through == previous.through && next.sha256 != previous.sha256)
                })
            }) {
                return Err(err("HISTORY_GAP_ARCHIVE_REGRESSION"));
            }
        }
        let replay_digest = if let Some(replay) = replay {
            let old = previous.ok_or_else(|| err("BASELINE_REQUIRED"))?;
            if !replay.resumes(old) || old.reference.journal_seq >= s.reference.journal_seq {
                return Err(err("STALE_BASELINE"));
            }
            let staged = replay.staged;
            let end = staged.diagnostic_view(chain)?;
            if !end.is_valid() || staged.reorg_pending(chain)?
                || end.reference.journal_seq != s.reference.journal_seq {
                return Err(err("JOURNAL_INCOMPLETE_TAIL"));
            }
            if end.reference != s.reference || *end.pools != s.pools {
                return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
            }
            let mut binding = staged.owners[chain].publisher.lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            binding.applied_fact_digest.take()
        } else {
            None
        };
        // An authoritative baseline can supersede a branch or scope
        // without a preceding journal barrier. Once its ancestry checks
        // pass, the old handles must stay revoked even if staging fails.
        if publisher.pending.is_some()
            || previous.is_some_and(|old| {
                s.reference.canonical_epoch > old.reference.canonical_epoch
                    || scope_changed(&old.reference, &s.reference)
            })
        {
            RecoveryFloor::revoke(&mut publisher.pending, previous, &s)?;
        }
        #[cfg(test)]
        if let Some(hook) = &owner.on_build {
            hook()?;
        }
        let graph = if let Some(old) = previous {
            old.graph
                .update_validated(&validated)?
                .map_or_else(|| old.graph.clone(), Arc::new)
        } else {
            Arc::new(Graph::default().update_validated(&validated)?.unwrap_or_default())
        };
        if graph.adjacency.is_empty() {
            // Even a first baseline can establish that an older funded
            // snapshot is no longer authoritative.
            RecoveryFloor::revoke(&mut publisher.pending, previous, &s)?;
            return Err(err("NO_QUOTE_CAPABLE_SCOPE"));
        }
        let graph_version = previous
            .map_or(0, |old| old.graph_version)
            .checked_add(1)
            .ok_or_else(|| err("GRAPH_VERSION_OVERFLOW"))?;
        let view_id = hash(&s.reference)?;
        let valid = Arc::new(AtomicBool::new(true));
        let protocol_views = protocol_view::partition(
            xone_domain::PoolEncoding::new(&s.pools)?,
            &graph,
            &s.reference,
            graph_version,
            &view_id,
            valid.clone(),
        )?;
        let view = QuoteView {
            policy: self.policy.clone(),
            protocol_views,
            reference: s.reference.clone(),
            pools: validated.pools().clone(),
            validated,
            graph,
            graph_version,
            view_id,
            source: s.source,
            history_gaps: s.history_gaps,
            history_gap_archive: s.history_gap_archive,
            valid,
            journal_conflict: Arc::new(AtomicBool::new(false)),
            estimated: Default::default(),
        }
        .shared(previous)?;
        self.publish(view, true)?;
        if previous.is_none_or(|old| old.reference != s.reference) {
            publisher.applied_fact_digest = replay_digest;
        }
        publisher.pending = None;
        Ok(())
    }
    pub fn apply(&self, r: Record) -> Result<()> {
        self.apply_record(r, PayloadSource::ExternalRecord)
    }

    /// A partial journal unit cannot establish the next Solana Bank's evidence.
    pub fn apply_journal(
        &self,
        kind: String,
        reference: SnapshotRef,
        pools: Vec<Pool>,
        normalized_facts: Option<xone_domain::facts::FactBatch>,
    ) -> Result<()> {
        if kind == "BLOCK_COMMIT" && reference.block.chain_key.starts_with("solana:") {
            return Err(err("SOLANA_BLOCK_SNAPSHOT_REQUIRED"));
        }
        self.apply_journal_parts(
            kind,
            reference,
            pools,
            normalized_facts,
            PayloadSource::JournalUnit,
        )
    }

    /// Apply a complete unit after transport integrity checks. Compare Bank
    /// metadata under the same publisher lock that advances the journal.
    pub fn apply_journal_snapshot(
        &self,
        kind: String,
        snapshot: Snapshot,
        normalized_facts: Option<xone_domain::facts::FactBatch>,
    ) -> Result<()> {
        let chain = &snapshot.reference.block.chain_key;
        let payload = if kind == "BLOCK_COMMIT" && chain.starts_with("solana:") {
            if normalized_facts.is_some() {
                return Err(err("SOLANA_BLOCK_FACTS_UNEXPECTED"));
            }
            PayloadSource::SolanaBlock(JournalMetadata {
                source: snapshot.source,
                history_gaps: snapshot.history_gaps,
                history_gap_archive: snapshot.history_gap_archive,
            })
        } else if kind != "ONLINE_SCOPE_REVOKED" && snapshot.history_gap_archive.is_some() {
            return Err(err("HISTORY_GAP_ARCHIVE_REQUIRES_BASELINE"));
        } else if kind == "BLOCK_COMMIT" && chain == "evm:56" {
            PayloadSource::BscBlock(snapshot.source)
        } else {
            PayloadSource::JournalUnit
        };
        self.apply_journal_parts(
            kind,
            snapshot.reference,
            snapshot.pools,
            normalized_facts,
            payload,
        )
    }

    // Units carry no Record payload hash; derive it from the ordered pools.
    fn apply_journal_parts(
        &self,
        kind: String,
        reference: SnapshotRef,
        pools: Vec<Pool>,
        normalized_facts: Option<xone_domain::facts::FactBatch>,
        payload: PayloadSource,
    ) -> Result<()> {
        self.apply_record(
            Record {
                reference,
                kind,
                normalized_facts,
                pools,
                record_id: String::new(),
                payload_hash: String::new(),
            },
            payload,
        )
    }

    fn apply_record(&self, mut r: Record, source: PayloadSource) -> Result<()> {
        if ![
            "BLOCK_COMMIT",
            "REORG_COMMIT",
            "REORG_BEGIN",
            "ONLINE_SCOPE_REVOKED",
        ]
        .contains(&r.kind.as_str())
        {
            return Err(err("RECORD_KIND_NOT_ONLINE"));
        }
        let encoded = match &source {
            PayloadSource::ExternalRecord => r.validated_pool_encoding()?,
            _ => {
                let encoded = xone_domain::PoolEncoding::new(&r.pools)?;
                r.payload_hash = encoded.digest().to_owned();
                r.validate_facts()?;
                encoded
            }
        };
        let chain = &r.reference.block.chain_key;
        let owner = self
            .owners
            .get(chain)
            .ok_or_else(|| err("BASELINE_REQUIRED"))?;
        let mut publisher = owner
            .publisher
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        if publisher.pending.is_some() {
            return Err(err("REANCHOR_REQUIRED"));
        }
        let head = self.head(chain)?.ok_or_else(|| err("BASELINE_REQUIRED"))?;
        let old = &head;
        let validated = Self::validate_scope(owner, &r.reference, &r.pools, Some(old))?;
        if r.reference.writer_epoch < old.reference.writer_epoch {
            return Err(err("WRITER_FENCED"));
        }
        if let Some(begin) = self.barrier(chain)? {
            if old.journal_conflict.load(Ordering::Acquire) {
                return Err(err("REANCHOR_REQUIRED"));
            }
            if r.reference.journal_seq == begin.reference.journal_seq {
                if r.kind == begin.kind
                    && r.reference == begin.reference
                    && r.pools == begin.pools
                    && r.normalized_facts == begin.normalized_facts
                {
                    return Ok(());
                }
                old.fence_journal_conflict();
                return Err(err("DUPLICATE_CONTENT_CONFLICT"));
            }
            if begin.kind == "ONLINE_SCOPE_REVOKED" {
                if r.kind != "REORG_BEGIN"
                    || r.reference.journal_seq
                        != begin
                            .reference
                            .journal_seq
                            .checked_add(1)
                            .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?
                    || r.reference.canonical_epoch
                        != begin
                            .reference
                            .canonical_epoch
                            .checked_add(1)
                            .ok_or_else(|| err("EPOCH_OVERFLOW"))?
                    || r.reference.block != begin.reference.block
                    || r.pools != begin.pools
                    || r.reference.writer_epoch != begin.reference.writer_epoch
                    || r.reference.online_generation != begin.reference.online_generation
                    || r.reference.scope_hash != begin.reference.scope_hash
                    || r.reference.adapter_set_hash != begin.reference.adapter_set_hash
                {
                    return Err(err("REORG_BEGIN_MISMATCH"));
                }
                return self.begin_barrier(old, r);
            }
            if r.kind != "REORG_COMMIT"
                || r.reference.journal_seq
                    != begin
                        .reference
                        .journal_seq
                        .checked_add(1)
                        .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?
                || r.reference.canonical_epoch != begin.reference.canonical_epoch
                || r.reference.writer_epoch != begin.reference.writer_epoch
                || r.reference.online_generation != begin.reference.online_generation
                || r.reference.scope_hash != begin.reference.scope_hash
                || r.reference.adapter_set_hash != begin.reference.adapter_set_hash
            {
                return Err(err("REORG_COMMIT_MISMATCH"));
            }
            if let Some(facts) = &r.normalized_facts {
                if facts.reverted_blocks.first() != Some(&begin.reference.block) {
                    return Err(err("REORG_COMMIT_MISMATCH"));
                }
            }
        } else {
            if r.reference.journal_seq == old.reference.journal_seq {
                if !matches!(r.kind.as_str(), "BLOCK_COMMIT" | "REORG_COMMIT")
                    || r.reference != old.reference
                    || r.pools != *old.pools
                {
                    old.fence_journal_conflict();
                    return Err(err("DUPLICATE_CONTENT_CONFLICT"));
                }
                let digest = hash(&(&r.kind, &r.normalized_facts))?;
                if publisher
                    .applied_fact_digest
                    .as_ref()
                    .is_some_and(|expected| *expected != digest)
                {
                    old.fence_journal_conflict();
                    return Err(err("DUPLICATE_CONTENT_CONFLICT"));
                }
                if !old.is_valid() {
                    return Err(err("REANCHOR_REQUIRED"));
                }
                if let PayloadSource::SolanaBlock(bank) = &source {
                    bank.check_solana(old, true)?;
                }
                // Only a validated duplicate on a live checkpoint may bind
                // an unknown digest. Suspended views still detect conflicts.
                publisher.applied_fact_digest.get_or_insert(digest);
                return Ok(());
            }
            if r.reference.journal_seq
                != old
                    .reference
                    .journal_seq
                    .checked_add(1)
                    .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?
            {
                return Err(err("JOURNAL_SEQUENCE_GAP"));
            }
            if r.reference.online_generation != old.reference.online_generation {
                return Err(err("GENERATION_MISMATCH"));
            }
            if r.kind == "REORG_COMMIT" {
                return Err(err("REORG_BEGIN_REQUIRED"));
            }
            if r.kind == "REORG_BEGIN" {
                if r.reference.canonical_epoch
                    != old
                        .reference
                        .canonical_epoch
                        .checked_add(1)
                        .ok_or_else(|| err("EPOCH_OVERFLOW"))?
                    || r.reference.block != old.reference.block
                    || r.pools != *old.pools
                    || r.reference.writer_epoch != old.reference.writer_epoch
                    || r.reference.adapter_set_hash != old.reference.adapter_set_hash
                    || r.reference.scope_hash != old.reference.scope_hash
                {
                    return Err(err("REORG_BEGIN_MISMATCH"));
                }
                return self.begin_barrier(old, r);
            }
            if r.kind == "ONLINE_SCOPE_REVOKED" {
                if r.reference.canonical_epoch != old.reference.canonical_epoch
                    || r.reference.writer_epoch != old.reference.writer_epoch
                    || r.reference.block != old.reference.block
                    || r.pools != *old.pools
                    || r.reference.scope_hash != old.reference.scope_hash
                    || r.reference.adapter_set_hash != old.reference.adapter_set_hash
                {
                    return Err(err("SCOPE_REVOCATION_MISMATCH"));
                }
                return self.begin_barrier(old, r);
            }
            let first = r
                .normalized_facts
                .as_ref()
                .filter(|facts| facts.is_avalanche_settlement())
                .and_then(|facts| facts.blocks.first())
                .map_or(&r.reference.block, |facts| &facts.block);
            if r.reference.canonical_epoch != old.reference.canonical_epoch
                || !first.extends(&old.reference.block)
                || r.reference.scope_hash != old.reference.scope_hash
                || r.reference.adapter_set_hash != old.reference.adapter_set_hash
            {
                return Err(err("BLOCK_CONTINUITY"));
            }
            if let PayloadSource::SolanaBlock(bank) = &source {
                if r.reference.writer_epoch != old.reference.writer_epoch {
                    return Err(err("BLOCK_CONTINUITY"));
                }
                bank.check_solana(old, false)?;
            }
            if let Some(facts) = &r.normalized_facts {
                liquidity_transition::check(&old.pools, &r.pools, facts)?;
            }
        }
        #[cfg(test)]
        if let Some(hook) = &owner.on_build {
            hook()?;
        }
        let updated = old.graph.update_validated(&validated)?;
        let changed = updated.is_some();
        let graph = updated.map_or_else(|| old.graph.clone(), Arc::new);
        let admission_changed = graph.excluded_pools != old.graph.excluded_pools;
        let is_reorg = r.reference.canonical_epoch != old.reference.canonical_epoch;
        if !is_reorg && !old.is_valid() {
            return Err(err("REANCHOR_REQUIRED"));
        }
        let quote_capability_changed = graph.adjacency.is_empty() != old.graph.adjacency.is_empty();
        // A writer handoff on a verified child fences old writes, not quotes
        // from its ancestors. Keep one revocation flag across that boundary.
        let invalidate_old = is_reorg || admission_changed || quote_capability_changed;
        let valid = if invalidate_old {
            // A complete canonical unit still advances the reader when no
            // quote edges are admitted. view() keeps that bank non-ready;
            // the next qualified unit may restore routes without rewinding.
            Arc::new(AtomicBool::new(true))
        } else {
            old.valid.clone()
        };
        let view_id = hash(&r.reference)?;
        let graph_version = old
            .graph_version
            .checked_add(u64::from(changed))
            .ok_or_else(|| err("GRAPH_VERSION_OVERFLOW"))?;
        let protocol_views = protocol_view::partition(
            encoded,
            &graph,
            &r.reference,
            graph_version,
            &view_id,
            valid.clone(),
        )?;
        let applied_fact_digest = hash(&(&r.kind, &r.normalized_facts))?;
        let metadata = match source {
            PayloadSource::SolanaBlock(bank) => bank,
            other => JournalMetadata {
                source: match other {
                    PayloadSource::BscBlock(s) if s != old.source && is_parlia_evidence(&s) => s,
                    _ => old.source.clone(),
                },
                history_gaps: old.history_gaps.clone(),
                history_gap_archive: old.history_gap_archive.clone(),
            },
        };
        let next = QuoteView {
            policy: self.policy.clone(),
            protocol_views,
            reference: r.reference.clone(),
            pools: validated.pools().clone(),
            validated,
            graph,
            graph_version,
            view_id,
            source: metadata.source,
            history_gaps: metadata.history_gaps,
            history_gap_archive: metadata.history_gap_archive,
            valid,
            journal_conflict: Arc::new(AtomicBool::new(false)),
            estimated: Default::default(),
        }
        .shared(Some(old))?;
        self.publish(next, invalidate_old)?;
        publisher.applied_fact_digest = Some(applied_fact_digest);
        Ok(())
    }
}
