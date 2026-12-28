//! Normal Parser-owned public Yellowstone ingestion. All owner publication goes
//! through Parser::commit_snapshot; raw receipts and independent proofs are separate.
use super::*;
use super::scope_prewarm::PrewarmedScope;
use super::scope_transition::{
    previous_scope, reconstruct_committed_scope, verify_parent_transition, ScopeTransitionProof,
};
use crate::{
    async_frame_wal::StreamWalWriter,
    bank_manifest::{AdmittedCatalog, BankManifest, VerifiedManifest},
    rpc::FinalizedBankWitness,
    stream::*,
    yellowstone::{Subscription, TransportConfig},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, ops::Bound::{Excluded, Unbounded}};
use xone_config::{YellowstoneConfig, YellowstoneSourceConfig};
use xone_domain::{BlockRef, SnapshotRef};

#[path = "bank_source_order.rs"]
mod bank_source_order;

#[derive(Clone, Debug, Default, Serialize)]
pub struct StreamStatus {
    pub phase: String,
    pub source_id: String,
    pub source_switches: u64,
    pub session_id: String,
    pub wal_generation: u64,
    pub captured_cursor: u64,
    pub buffered_frames: u64,
    pub committed_cursor: u64,
    pub source_sequence: u64,
    pub replay_records: u64,
    pub replay_sufficient: bool,
    pub session_committed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_scope_session: Option<String>,
    pub requested_from_slot: Option<u64>,
    pub replay_first_available_slot: Option<u64>,
    pub received_bank_slot: Option<u64>,
    pub complete_bank_slot: Option<u64>,
    pub published_bank_slot: Option<u64>,
    pub source_to_receive_ms: Option<u64>,
    pub receive_to_publish_ms: Option<u64>,
    pub catalog_identity: String,
    pub archive_handoffs_pending: usize,
    pub archive_handoff_last_error: String,
    pub last_error: String,
    #[serde(skip)]
    pub(super) last_live_publication: Option<LivePublication>,
}

#[derive(Clone, Debug)]
pub(super) struct LivePublication {
    pub reference: SnapshotRef,
    pub session_id: String,
    pub source_id: String,
    pub wal_generation: u64,
    pub catalog_identity: String,
    pub epoch: u64,
}

struct PendingBank {
    proof: VerifiedManifest,
    receive_timestamp_ms: u64,
}

struct ReplayedScopeTransition {
    proof: ScopeTransitionProof,
    previous_manifest: BankManifest,
    previous_catalog: AdmittedCatalog,
}

struct ScopePrewarmTask {
    session_id: String,
    identity: String,
    pool_ids: Vec<String>,
    priority_deadline: Option<tokio::time::Instant>,
    handle: tokio::task::JoinHandle<Result<PrewarmedScope>>,
}

impl Drop for ScopePrewarmTask {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

enum StreamInput {
    Captured(CapturedFrame),
    Prewarmed(Result<PrewarmedScope>),
}
/// Stored inside Snapshot.source so the existing prepared Unit, local owner DB,
/// Kafka JournalUnit and bootstrap all bind the same immutable evidence hashes.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamEvidence {
    pub version: u32,
    pub kind: String,
    pub source_id: String,
    pub session_id: String,
    pub proto_commit: String,
    pub bank_id: u64,
    pub wal_generation: u64,
    pub wal_cursor: u64,
    pub wal_record_sha256: String,
    pub manifest_sha256: String,
    #[serde(default)]
    pub manifest_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) manifest_pool_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) intermediate_manifests: Vec<crate::owner_scope::NativeManifestRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) bank_account_state: Option<BankAccountState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) finalized_witness: Option<FinalizedBankWitness>,
    pub catalog_revision: u64,
    pub catalog_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) operator_catalog_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) scope_transition: Option<ScopeTransitionProof>,
}

pub(super) fn check_finalized_bank_position(
    block: &BlockRef,
    parent: &BankAnchor,
    intermediate_parents: &[BankAnchor],
    previous: &BlockRef,
) -> Result<()> {
    if block.number_or_slot > previous.number_or_slot {
        // The latest assembled parent at or below the floor must be that
        // exact Bank. Otherwise the stream skipped or replaced the floor.
        let anchor = std::iter::once(parent)
            .chain(intermediate_parents.iter().rev())
            .find(|anchor| anchor.bank.slot <= previous.number_or_slot);
        if anchor.is_some_and(|anchor| {
            anchor.bank.slot != previous.number_or_slot || anchor.blockhash != previous.hash
        }) {
            return Err(err("STREAM_FINALIZED_PARENT_CONFLICT"));
        }
    }
    if block.number_or_slot < previous.number_or_slot
        || (block.number_or_slot == previous.number_or_slot && block != previous)
    {
        return Err(err("STREAM_FINALIZED_BANK_REGRESSION"));
    }
    Ok(())
}

fn check_finalized_bank_evidence(
    catalog_revision: u64,
    operator: &str,
    account_state: Option<&BankAccountState>,
    previous: &StreamEvidence,
    same_bank: bool,
) -> Result<()> {
    let previous_operator = previous.operator_catalog_identity.as_ref().unwrap_or(&previous.catalog_identity);
    if catalog_revision < previous.catalog_revision
        || (catalog_revision == previous.catalog_revision && operator != previous_operator)
    {
        return Err(err("STREAM_CATALOG_REVISION_REGRESSION"));
    }
    if same_bank
        && previous.bank_account_state.as_ref().zip(account_state)
            .is_some_and(|(old, new)| old.scope_sha256 == new.scope_sha256 && old.state_sha256 != new.state_sha256)
    {
        return Err(err("STREAM_FINALIZED_BANK_STATE_CONFLICT"));
    }
    Ok(())
}

// StreamAssembler proves every jump between successive parents. Keep the
// unobserved prefix and the actual intermediate Banks until history has
// been archived, but never schedule work for proven skipped slots.
fn append_stream_gaps(gaps: &mut Vec<Gap>, floor: u64, material: &ScopeMaterial, reason: &str) {
    let old_len = gaps.len();
    for (index, anchor) in material.intermediate_parents.iter()
        .chain(std::iter::once(&material.bank.parent))
        .enumerate()
    {
        let to = anchor.bank.slot;
        if to <= floor {
            continue;
        }
        if gaps.len() > old_len {
            if let Some(last) = gaps.last_mut().filter(|last| last.to.checked_add(1) == Some(to)) {
                last.to = to;
                continue;
            }
        }
        gaps.push(Gap { from: if index == 0 { floor + 1 } else { to }, to, reason: reason.into() });
    }
}

pub(super) fn reconcile_finalized_bank_floor(
    snapshot: &mut Snapshot,
    material: &ScopeMaterial,
    floor: &SnapshotRef,
    committed_source: &str,
    committed_gaps: &[Gap],
) -> Result<()> {
    let evidence: StreamEvidence = serde_json::from_str(&snapshot.source)
        .map_err(|_| err("STREAM_EVIDENCE_ENCODING"))?;
    let parent = &material.bank.parent;
    if let Ok(previous) = serde_json::from_str::<StreamEvidence>(committed_source) {
        check_finalized_bank_evidence(
            evidence.catalog_revision,
            evidence.operator_catalog_identity.as_ref().unwrap_or(&evidence.catalog_identity),
            evidence.bank_account_state.as_ref(),
            &previous,
            snapshot.reference.block == floor.block,
        )?;
        if parent.bank.slot == floor.block.number_or_slot && parent.blockhash == floor.block.hash {
            if let Some((old, new)) = previous.bank_account_state.as_ref()
                .zip(material.parent_account_state.as_ref())
                .filter(|(old, new)| old.scope_sha256 == new.scope_sha256)
            {
                check_parent_state(Some(floor), Some(old), None, parent, new)?;
            }
        }
    }
    if evidence.scope_transition.as_ref().is_some_and(|transition| transition.previous() != floor) {
        return Err(err("STREAM_SCOPE_TRANSITION_SOURCE_CHANGED"));
    }

    // This candidate was built against a different disk watermark. Inherit
    // canonical gaps from the verified Kafka Unit.
    snapshot.history_gaps = committed_gaps.to_vec();
    append_stream_gaps(
        &mut snapshot.history_gaps,
        floor.block.number_or_slot,
        material,
        "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN",
    );
    Ok(())
}

pub(super) struct SourceRegistration {
    path: std::path::PathBuf,
    body: serde_json::Value,
    ttl: u64,
    retention_pin: Option<Arc<std::fs::File>>,
}
impl SourceRegistration {
    pub(super) fn open(
        parser: &Parser,
        target: &Chain,
        source: &YellowstoneSourceConfig,
        catalog: (&AdmittedCatalog, &str),
        session: &str,
        from_slot: Option<u64>,
    ) -> Result<Self> {
        let directory = parser.config.resolve(&source.manifest_directory);
        std::fs::create_dir_all(&directory).map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))?;
        let retention_pin = if parser.config.config.yellowstone[&target.key].shared_reclamation {
            Some(Arc::new(xone_bank_source::pin_shared_session(&directory, session)
                .map_err(|error| err(&error.to_string()))?))
        } else {
            None
        };
        let (catalog, identity) = catalog;
        let mut body = json!({
            "version": 1,
            "chain_key": target.key,
            "genesis_hash": target.genesis_hash,
            "source_id": source.source_id,
            "session_id": session,
            "catalog_identity": identity,
            "catalog_revision": catalog.revision,
            "scope_accounts": crate::rpc::required_scope(target)?,
            "expires_ms": 0,
        });
        if let Some(slot) = from_slot {
            body["from_slot"] = json!(slot);
        }
        let mut result = Self {
            path: directory.join(format!("{session}.request")),
            body,
            ttl: parser.config.config.control.lease_ttl_ms.min(300_000),
            retention_pin,
        };
        result.refresh()?;
        Ok(result)
    }
    pub(super) fn retention_pin(&self) -> Option<Arc<std::fs::File>> {
        self.retention_pin.clone()
    }
    pub(super) fn refresh(&mut self) -> Result<()> {
        use std::io::Write;

        let now = now_ms();
        if self.body["expires_ms"].as_u64().unwrap_or(0) > now.saturating_add(self.ttl / 2) {
            return Ok(());
        }
        let expiry = json!(now.saturating_add(self.ttl));
        let previous_expiry = std::mem::replace(&mut self.body["expires_ms"], expiry);
        let tmp = self.path.with_extension("request.tmp");
        let result = (|| {
            let bytes =
                serde_json::to_vec(&self.body).map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))?;
            if self.retention_pin.is_none() {
                std::fs::write(&tmp, bytes).map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))?;
                return std::fs::rename(&tmp, &self.path)
                    .map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"));
            }

            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options
                .open(&tmp)
                .map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))?;
            let published = (|| {
                file.write_all(&bytes)
                    .map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))?;
                xone_bank_source::share_exchange_file(&file)
                    .map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))?;
                std::fs::rename(&tmp, &self.path).map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))
            })();
            if published.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            published
        })();
        if result.is_err() {
            self.body["expires_ms"] = previous_expiry;
        }
        result
    }
}
impl Drop for SourceRegistration {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(self.path.with_extension("request.tmp"));
    }
}

impl Parser {
    pub(super) fn source_session_id(&self, config: &YellowstoneConfig, session: String) -> String {
        if !config.shared_reclamation {
            return session;
        }
        // Include the stable replica and the process incarnation supplied by
        // deployment. Pod PID and local clocks can agree across replicas.
        let mut identity = Sha256::new();
        identity.update(self.config.config.journal.kafka.replica_id.as_bytes());
        identity.update([0]);
        identity.update(self.config.config.control.instance_id.as_bytes());
        format!("{session}-{}-gc1", hex::encode(&identity.finalize()[..16]))
    }

    pub fn stream_status(&self, chain: &str) -> Result<StreamStatus> {
        self.stream_statuses
            .get(chain)
            .ok_or_else(|| err("STREAM_NOT_CONFIGURED"))?
            .lock()
            .map(|status| status.clone())
            .map_err(|_| err("STREAM_STATUS_LOCK"))
    }
    pub(super) fn stream_update(&self, chain: &str, update: impl FnOnce(&mut StreamStatus)) {
        if let Some(mut status) = self
            .stream_statuses
            .get(chain)
            .and_then(|slot| slot.lock().ok())
        {
            let waiting = status.publishing_bank();
            update(&mut status);
            if waiting && !status.publishing_bank() {
                if status.phase == "LIVE" {
                    self.bank_signals[chain].send_modify(|_| {});
                } else {
                    self.cancel_bank_wait(chain);
                }
            }
        }
    }
    pub(super) fn admitted_chain(&self, chain: &Chain) -> Result<(Chain, Option<String>, BTreeMap<String, u64>)> {
        let Some(cfg) = self.config.config.yellowstone.get(&chain.key) else {
            return Ok((chain.clone(), None, BTreeMap::new()));
        };
        let runtime = self.load_runtime_catalog(chain, cfg)?;
        let admitted = self.validate_admitted_catalog(chain, &runtime.catalog)?;
        Ok((admitted, Some(runtime.catalog.identity()?), runtime.tracked_pool_slots()))
    }
    fn same_operator_catalog(&self, chain: &Chain, cfg: &YellowstoneConfig, operator_identity: &str) -> Result<super::catalog_discovery::RuntimeCatalog> {
        let runtime = self.load_runtime_catalog(chain, cfg)?;
        if runtime.operator_identity != operator_identity {
            return Err(err("STREAM_ADMITTED_CATALOG_CHANGED"));
        }
        Ok(runtime)
    }

    pub(super) fn authorized_receipt(&self, chain: &Chain, source: &str) -> Result<StreamEvidence> {
        let cfg = &self.config.config.yellowstone[&chain.key];
        let evidence: StreamEvidence = serde_json::from_str(source)
            .map_err(|_| err("STREAM_OWNER_EVIDENCE_REQUIRED"))?;
        let authorized = AdmittedCatalog::load(&self.config.resolve(&cfg.catalog_file), chain, cfg)?;
        if evidence.operator_catalog_identity.as_ref().unwrap_or(&evidence.catalog_identity) != &authorized.identity()? {
            return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
        }
        Ok(evidence)
    }

    pub(super) fn check_receipt_session(evidence: &StreamEvidence, status: &StreamStatus) -> Result<()> {
        if !status.session_committed
            || status.session_id != evidence.session_id
            || status.source_id != evidence.source_id
            || status.wal_generation != evidence.wal_generation
            || status.committed_cursor != evidence.wal_cursor
            || status.catalog_identity != evidence.catalog_identity
        {
            return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
        }
        Ok(())
    }

    pub(super) fn check_serving_receipt(&self, chain: &Chain, snapshot: &Snapshot, status: &StreamStatus) -> Result<()> {
        Self::check_receipt_session(&self.authorized_receipt(chain, &snapshot.source)?, status)
    }

    fn pending_scope_replay(&self, chain: &Chain, cfg: &YellowstoneConfig) -> Result<bool> {
        let Some(previous) = self.stores[&chain.key].lock().map_err(|_| err("STATE_LOCK_POISONED"))?.persisted_snapshot()? else {
            return Ok(false);
        };
        // load_scope_manifest uses the persisted chain key to look up its owner.
        if previous.reference.block.chain_key != chain.key {
            return Err(err("BASELINE_WRONG_CHAIN"));
        }
        let Ok(evidence) = serde_json::from_str::<StreamEvidence>(&previous.source) else {
            return Ok(false);
        };
        if evidence.bank_account_state.is_none() {
            return Ok(false);
        }
        let runtime = self.load_runtime_catalog(chain, cfg)?;
        let previous_operator = evidence.operator_catalog_identity.as_ref().unwrap_or(&evidence.catalog_identity);
        if &runtime.operator_identity != previous_operator {
            return Ok(false);
        }
        let target = self.scope_target(chain, &runtime.catalog.chain(chain), &runtime.tracked_pool_slots())?;
        let target_ids = target.pools.iter().map(|pool| &pool.id).collect::<BTreeSet<_>>();
        let previous_ids = evidence.manifest_pool_ids.iter().collect::<BTreeSet<_>>();
        if runtime.catalog.identity()? == evidence.catalog_identity
            && (previous_ids.is_empty() || target_ids == previous_ids)
        {
            return Ok(false);
        }
        let path = crate::wal_segments::configured_wal_path(&self.config, &chain.key);
        match self.load_scope_manifest(cfg, &path, &previous, &evidence) {
            Ok((manifest, archive)) if manifest.version >= 2 => {
                match self.load_scope_catalog(chain, cfg, &path, &archive, &evidence) {
                    Ok(_) => Ok(true),
                    Err(error) if error.0 == "STREAM_SCOPE_TRANSITION_OLD_CATALOG_UNAVAILABLE" => Ok(false),
                    Err(error) => Err(error),
                }
            }
            Ok(_) => Ok(false),
            Err(error) if error.0 == "STREAM_SCOPE_TRANSITION_OLD_MANIFEST_UNAVAILABLE" => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn load_scope_manifest(
        &self,
        cfg: &YellowstoneConfig,
        wal_path: &std::path::Path,
        previous: &Snapshot,
        previous_evidence: &StreamEvidence,
    ) -> Result<(BankManifest, std::path::PathBuf)> {
        let chain = &previous.reference.block.chain_key;
        let commit = self.stores[chain].lock().map_err(|_| err("STATE_LOCK_POISONED"))?
            .recover_committed_wal()?;
        let filename = format!("{}-{}-{}.json", previous_evidence.session_id, previous.reference.block.number_or_slot, previous_evidence.bank_id);
        if previous_evidence.session_id.is_empty()
            || !previous_evidence.session_id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            || commit.session_id != previous_evidence.session_id || commit.cursor.sequence != previous_evidence.wal_cursor
        {
            return Err(err("STREAM_SCOPE_TRANSITION_SOURCE_CHANGED"));
        }
        let archive = wal_path.with_extension("archives").join(crate::wal_segments::owner_segment_name(&commit));
        for path in [wal_path.join("CAPTURED_MANIFESTS"), wal_path.join("NATIVE_MANIFESTS"), archive.join("NATIVE_MANIFESTS")] {
            match crate::bank_manifest::read_bounded::<BankManifest>(&path.join(&filename), cfg.max_manifest_bytes) {
                Ok(manifest) => return Ok((manifest, archive)),
                Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" => (),
                Err(error) => return Err(error),
            }
        }
        Err(err("STREAM_SCOPE_TRANSITION_OLD_MANIFEST_UNAVAILABLE"))
    }

    fn load_scope_catalog(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        wal_path: &std::path::Path,
        archived: &std::path::Path,
        evidence: &StreamEvidence,
    ) -> Result<AdmittedCatalog> {
        let identity = &evidence.catalog_identity;
        if !xone_domain::native_valuation::canonical_hex(identity, 32) {
            return Err(err("STREAM_SCOPE_TRANSITION_OLD_CATALOG_BINDING"));
        }
        for root in [wal_path, archived] {
            let path = root.join("NATIVE_CATALOGS").join(format!("{identity}.json"));
            match AdmittedCatalog::load(&path, chain, cfg) {
                Ok(catalog) if catalog.identity()? == *identity => return Ok(catalog),
                Ok(_) => return Err(err("STREAM_SCOPE_TRANSITION_OLD_CATALOG_BINDING")),
                Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" => (),
                Err(error) => return Err(error),
            }
        }
        // Legacy exact catalogs can be reused only when they still equal the
        // identity sealed in the old owner receipt.
        match AdmittedCatalog::load(&self.config.resolve(&cfg.catalog_file), chain, cfg) {
            Ok(catalog) if catalog.identity()? == *identity => Ok(catalog),
            Ok(_) => Err(err("STREAM_SCOPE_TRANSITION_OLD_CATALOG_UNAVAILABLE")),
            Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" => {
                Err(err("STREAM_SCOPE_TRANSITION_OLD_CATALOG_UNAVAILABLE"))
            }
            Err(error) => Err(error),
        }
    }

    fn prove_replayed_scope(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        wal_path: &std::path::Path,
        previous: &Snapshot,
        previous_evidence: &StreamEvidence,
        target: &VerifiedManifest,
        stop: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<ReplayedScopeTransition> {
        let (manifest, archived) = self.load_scope_manifest(cfg, wal_path, previous, previous_evidence)?;
        if manifest.version < 2 {
            return Err(err("STREAM_SCOPE_TRANSITION_OLD_NATIVE_WRITES_REQUIRED"));
        }
        let catalog = self.load_scope_catalog(chain, cfg, wal_path, &archived, previous_evidence)?;
        let scope = previous_scope(chain, &catalog, previous_evidence, &manifest)?;
        let check = || check_account_state_stop(stop);
        // Even a warm cache must produce a certificate reproducible from the
        // same durable inputs that the offline verifier will receive.
        let old = reconstruct_committed_scope(&previous.reference, previous_evidence, &manifest, scope.as_ref(), cfg.max_stream_updates, check)?;
        let proof = verify_parent_transition(&previous.reference, previous_evidence, &old, &manifest, target, cfg.max_stream_updates, check)?;
        Ok(ReplayedScopeTransition { proof, previous_manifest: manifest, previous_catalog: catalog })
    }
    fn check_prewarmed_scope(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        path: &std::path::Path,
        candidate: &PrewarmedScope,
        stop: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        let current = self.current(&chain.key)?;
        if candidate.previous != current.reference || candidate.first_bank.parent_hash != current.reference.block.hash {
            return Err(err("STREAM_PREWARM_ANCHOR_CHANGED"));
        }
        let old: StreamEvidence = serde_json::from_str(&current.source)
            .map_err(|_| err("STREAM_OWNER_EVIDENCE_REQUIRED"))?;
        let runtime = self.same_operator_catalog(chain, cfg, old.operator_catalog_identity.as_ref().unwrap_or(&old.catalog_identity))?;
        let desired = self.scope_target(chain, &runtime.catalog.chain(chain), &runtime.tracked_pool_slots())?;
        if candidate.catalog_identity != runtime.catalog.identity()? || candidate.pool_ids != pool_ids(&desired) {
            return Err(err("STREAM_PREWARM_SCOPE_CHANGED"));
        }
        self.prove_replayed_scope(chain, cfg, path, &current, &old, &candidate.first_proof, stop)?;
        Ok(())
    }

    fn scope_priority_deadline(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        previous: &SnapshotRef,
        progress_deadline: tokio::time::Instant,
    ) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        let age = now_ms().saturating_sub(previous.block.timestamp_ms);
        let limit = self.config.config.baseline_age_ms(&chain.key);
        let fresh_for = Duration::from_millis(limit.saturating_sub(age));
        let mut remaining = progress_deadline.saturating_duration_since(now).min(fresh_for);
        if self.control.get().is_some() {
            let writer = self.writers.get(&chain.key)?.try_lock().ok()?;
            let expires = tokio::time::Instant::from_std(writer.as_ref()?.deadline(&self.config));
            remaining = remaining.min(expires.saturating_duration_since(now));
        }
        // Leave time to resume the existing source without moving its deadline
        // or renewing its authority on behalf of the candidate.
        let wait = Duration::from_millis(cfg.connect_timeout_ms.min(cfg.idle_timeout_ms))
            .min(remaining / 2);
        (!wait.is_zero()).then(|| now + wait)
    }

    pub(super) fn validate_admitted_catalog(&self, chain: &Chain, catalog: &AdmittedCatalog) -> Result<Chain> {
        let chain = catalog.chain(chain);
        let mut validated = self.config.config.clone();
        let target = validated
            .chains
            .iter_mut()
            .find(|c| c.key == chain.key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        *target = chain.clone();
        validated.validate("chain-parser-rust")?;
        Ok(chain)
    }
    pub(super) fn validate_stream_publication(
        &self,
        chain: &Chain,
        snapshot: &Snapshot,
    ) -> Result<()> {
        self.validate_stream_evidence(chain, snapshot, false)
    }

    pub(super) fn validate_applied_stream_publication(&self, chain: &Chain, snapshot: &Snapshot) -> Result<()> {
        self.validate_stream_evidence(chain, snapshot, true)
    }

    fn validate_stream_evidence(&self, chain: &Chain, snapshot: &Snapshot, applied: bool) -> Result<()> {
        if self.source.is_some() {
            return Ok(());
        }
        let Some(cfg) = self.config.config.yellowstone.get(&chain.key) else {
            return Ok(());
        };
        let evidence: StreamEvidence = serde_json::from_str(&snapshot.source)
            .map_err(|_| err("STREAM_OWNER_EVIDENCE_REQUIRED"))?;
        let runtime = self.same_operator_catalog(
            chain, cfg, evidence.operator_catalog_identity.as_ref().unwrap_or(&evidence.catalog_identity),
        )?;
        if evidence.version != 1
            || evidence.proto_commit != PROJECTION_SCHEMA_COMMIT
            || !cfg.has_source(&evidence.source_id)
            || evidence.wal_cursor == 0
        {
            return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
        }
        if runtime.catalog.identity()? != evidence.catalog_identity {
            let durable = self.stores[&chain.key].lock().map_err(|_| err("STATE_LOCK_POISONED"))?
                .persisted_snapshot()?.ok_or_else(|| err("STREAM_OWNER_EVIDENCE_CHANGED"))?;
            let serving = self.stream_status(&chain.key)?;
            if serving.session_id != evidence.session_id || serving.source_id != evidence.source_id
                || serving.wal_generation != evidence.wal_generation || serving.catalog_identity != evidence.catalog_identity
                || serving.committed_cursor >= evidence.wal_cursor
            {
                return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
            }
            if applied {
                if durable.reference != snapshot.reference || durable.source != snapshot.source {
                    return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
                }
            } else {
                self.check_serving_receipt(chain, &durable, &serving)?;
                if !chain.pools.iter().all(|pool| durable.pools.iter().any(|old| old.pool_id == pool.id)) {
                    return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
                }
            }
            check_unchanged_pools(chain, &runtime.catalog)?;
        }
        if !cfg.finalized_witness_rpc_urls.is_empty()
            && evidence.finalized_witness.as_ref().is_none_or(|witness| {
                !witness.admitted_by(&cfg.finalized_witness_rpc_urls, &snapshot.reference.block)
            })
        {
            return Err(err("STREAM_FINALIZED_WITNESS_REQUIRED"));
        }
        require_fresh(self, chain, snapshot.reference.block.timestamp_ms)
    }
    pub(super) async fn run_stream(
        self,
        chain: Chain,
        cfg: YellowstoneConfig,
        stop: tokio::sync::watch::Receiver<bool>,
    ) {
        tokio::join!(
            self.run_stream_sessions(&chain, &cfg, stop.clone()),
            self.reconcile_archive_handoffs(&chain, &cfg, stop.clone()),
            self.run_catalog_discovery(&chain, &cfg, stop),
        );
    }

    async fn run_stream_sessions(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        // None requires a successful scope check before starting a session.
        let mut replay = None;
        let mut prewarmed = None;
        let primary = cfg.primary_source();
        let sources: Vec<_> = std::iter::once(&primary).chain(&cfg.failover_sources).collect();
        let mut source_index = 0;
        let mut order = bank_source_order::SourceOrder::new(sources.len());
        let mut source_failures = 0;
        let mut head_first_source = None;
        let mut replay_peers_exhausted = false;
        loop {
            if *stop.borrow() {
                break;
            }
            let source = sources[source_index];
            if prewarmed.is_none() {
                self.stream_update(&chain.key, |s| {
                    s.phase = "CONNECTING".into();
                    s.session_committed = false;
                    s.pending_scope_session = None;
                    s.received_bank_slot = None;
                    s.complete_bank_slot = None;
                    s.source_id = source.source_id.clone();
                });
            }
            let defer_expired_replay = sources.len() > 1 && !replay_peers_exhausted;
            let mut trace = pipeline_trace::Attempt::new("yellowstone");
            let result = self
                .stream_connection(
                    chain,
                    cfg,
                    source,
                    &mut stop,
                    &mut replay,
                    defer_expired_replay,
                    &mut prewarmed,
                    (&mut order, source_index),
                    &mut trace,
                )
                .await;
            if let Err(error) = &result {
                trace.failure(self, &chain.key, &error.0);
            }
            if prewarmed.is_some() && result.as_ref().is_err_and(|e| e.0 == "STREAM_SCOPE_PREWARMED") && !*stop.borrow() {
                replay = Some(true);
                continue;
            }
            prewarmed = None;
            let was_live = self
                .stream_status(&chain.key)
                .is_ok_and(|s| s.session_committed);
            // This gate immediately suppresses current()/ready before awaiting the
            // owner actor. Kafka publication, if started, must settle under it.
            self.stream_update(&chain.key, |s| {
                s.phase = "HEAD_FIRST_REQUIRED".into();
                s.pending_scope_session = None;
                s.last_error = result.as_ref().err().map_or(String::new(), |e| e.0.clone());
            });
            {
                let _actor = self.chain_actors[&chain.key].lock().await;
                // A failed replay check starts no session. Leave the persisted
                // snapshot and journal unchanged while retrying the check.
                if replay.is_some() {
                    if let Err(error) = self.revoke_scope(chain).await {
                        self.logger.event(
                            "error",
                            "stream_scope_revocation_failed",
                            json!({"chain_key":chain.key,"error_code":error.0}),
                        );
                    }
                }
                if let Some(pg) = self.control.get() {
                    let mut writer = self.writers[&chain.key].lock().await;
                    if let Some(active) = writer.as_mut() {
                        active.close(pg, &self.config).await;
                    }
                    *writer = None;
                }
            }
            if let Err(e) = &result {
                self.logger.event(
                    if replay.is_none() { "error" } else { "warn" },
                    "yellowstone_reanchor_required",
                    json!({"chain_key":chain.key,"error_code":e.0}),
                );
            }
            if *stop.borrow() {
                break;
            }
            // Local scope read failures must retry the check, even if their
            // error code would normally trigger provider failover.
            let Some(try_replay) = replay else {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(cfg.reconnect_delay_ms)) => continue,
                }
            };
            // Preserve replay when rotation or a transient subscription failure
            // prevents the provider from establishing the stream.
            let previous_replay = try_replay || was_live;
            let code = result.as_ref().err().map(|error| error.0.as_str());
            if was_live || !try_replay {
                head_first_source = None;
                replay_peers_exhausted = false;
            }
            let trying_replay_peer = try_replay
                && !was_live
                && head_first_source.is_some()
                && !replay_peers_exhausted;
            if code == Some("STREAM_SOURCE_REPLAY_EXPIRED")
                || (trying_replay_peer && code.is_some_and(failover_eligible))
            {
                // Visit each remaining source at most once during this search.
                // Returning to the first expired source enables HEAD_FIRST there.
                if head_first_source.is_none() {
                    order.reset();
                    head_first_source = Some(source_index);
                }
                source_index = order.next(source_index, head_first_source);
                replay_peers_exhausted = head_first_source == Some(source_index);
                source_failures = 0;
                replay = Some(true);
                self.stream_update(&chain.key, |s| {
                    s.source_switches = s.source_switches.saturating_add(1);
                });
                continue;
            }
            replay = match code {
                Some(
                    "STREAM_WAL_SEGMENT_ROTATED"
                    | "STREAM_FRAME_ONLY_SEGMENT_ROTATED"
                    | "YELLOWSTONE_CONNECT"
                    | "YELLOWSTONE_CONNECT_DEADLINE"
                    | "YELLOWSTONE_NOT_READY"
                    | "YELLOWSTONE_SUBSCRIBE_UNAVAILABLE"
                    | "YELLOWSTONE_SUBSCRIBE_DEADLINE"
                    | "NATIVE_SOURCE_SHARED_LOCK_BUSY"
                    | "NATIVE_SOURCE_SHARED_LOCK_IO"
                    | "STREAM_FINALIZED_WITNESS_UNAVAILABLE"
                    | "STREAM_FINALIZED_WITNESS_GENESIS"
                    | "STREAM_FINALIZED_WITNESS_CONFLICT",
                ) => Some(previous_replay),
                Some("STREAM_QUALIFIED_CATALOG_CHANGED" | "STREAM_SCOPE_CHANGED") => None,
                Some("STREAM_ADMITTED_CATALOG_CHANGED") => Some(false),
                _ => Some(was_live),
            };
            if sources.len() > 1 && code.is_some_and(failover_eligible) {
                source_failures = if was_live { 1 } else { source_failures + 1 };
                if source_failures >= 2 {
                    source_index = order.next(source_index, None);
                    source_failures = 0;
                    replay = Some(previous_replay);
                    self.stream_update(&chain.key, |s| {
                        s.source_switches = s.source_switches.saturating_add(1);
                    });
                }
            } else {
                source_failures = 0;
            }
            tokio::select! { _=stop.changed()=>{}, _=tokio::time::sleep(Duration::from_millis(cfg.reconnect_delay_ms))=>{} }
        }
        self.stream_update(&chain.key, |s| s.phase = "STOPPED".into());
    }

    async fn reconcile_archive_handoffs(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        let path = crate::wal_segments::configured_wal_path(&self.config, &chain.key);
        let (limits, _, max_bytes) = wal_retention_limits(cfg);
        let mut after = String::new();
        while !*stop.borrow() {
            let result: Result<()> = async {
                let mut pending = self.stores[&chain.key]
                    .lock()
                    .map_err(|_| err("STATE_LOCK_POISONED"))?
                    .archive_handoffs()?;
                let count = pending.len();
                self.stream_update(&chain.key, |status| status.archive_handoffs_pending = count);
                let Some(name) = pending.keys().find(|name| name.as_str() > after.as_str())
                    .or_else(|| pending.keys().next()).cloned()
                else {
                    return Ok(());
                };
                let Ok(permit) = self.archived_bank_reads[&chain.key].clone().try_lock_owned() else {
                    return Ok(());
                };
                after.clone_from(&name);
                let handoff = pending.remove(&name)
                    .ok_or_else(|| err("WAL_ARCHIVE_HANDOFF_BINDING"))?;
                let commit_id = handoff.proof.commit_id.clone();
                let archive = path.clone();
                let shutdown = stop.clone();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    crate::wal_segments::recover_rotated_refs(
                        &archive, &handoff.proof, &handoff.refs, limits, max_bytes,
                        &|| *shutdown.borrow(),
                    )
                }).await.map_err(|_| err("WAL_SEGMENT_WORKER"))??;
                // The historical scan holds neither the chain actor nor the owner store.
                self.stores[&chain.key]
                    .lock()
                    .map_err(|_| err("STATE_LOCK_POISONED"))?
                    .finish_archive_handoff(&name, &commit_id)?;
                self.stream_update(&chain.key, |status| {
                    status.archive_handoffs_pending = status.archive_handoffs_pending.saturating_sub(1);
                    status.archive_handoff_last_error.clear();
                });
                Ok(())
            }.await;
            if let Err(error) = result {
                if *stop.borrow() {
                    break;
                }
                self.stream_update(&chain.key, |status| {
                    status.archive_handoff_last_error = error.0.clone();
                });
                self.logger.event(
                    "warn",
                    "yellowstone_archive_handoff_pending",
                    json!({"chain_key":chain.key,"error_code":error.0}),
                );
            }
            tokio::select! {
                _ = stop.changed() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        }
    }

    async fn stream_connection(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        source: &YellowstoneSourceConfig,
        stop: &mut tokio::sync::watch::Receiver<bool>,
        replay: &mut Option<bool>,
        defer_expired_replay: bool,
        next_connection: &mut Option<PrewarmedScope>,
        (order, source_index): (&mut bank_source_order::SourceOrder, usize),
        trace: &mut pipeline_trace::Attempt,
    ) -> Result<()> {
        let mut first_qualification = Some(std::time::Instant::now());
        let prewarmed = next_connection.take();
        let planned_handoff = prewarmed.is_some();
        let path = crate::wal_segments::configured_wal_path(&self.config, &chain.key);
        let decoder = &self.decoder_failures[&chain.key];
        {
            let _actor = self.chain_actors[&chain.key].lock().await;
            self.recover_prepared_owner(chain, false).await?;
        }
        // Check after owner recovery so an uncertain store can be reopened,
        // before touching the WAL, registering a source or subscribing.
        let try_replay = match *replay {
            Some(value) => value,
            None => {
                let pending = self.pending_scope_replay(chain, cfg)?;
                *replay = Some(pending);
                pending
            }
        };
        let (wal_limits, max_segments, _) = wal_retention_limits(cfg);
        if !path.try_exists().map_err(|_| err("WAL_SEGMENT_READ"))? {
            let _actor = self.chain_actors[&chain.key].lock().await;
            let pending = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .defer_archive_handoff(max_segments)?;
            self.stream_update(&chain.key, |status| status.archive_handoffs_pending = pending);
            if pending == 0 {
                crate::wal_segments::sync_archive_handoff(&path)?;
            }
        }
        let limits = StreamLimits {
            max_bytes: cfg.max_stream_bytes,
            max_slots: cfg.max_stream_slots,
            max_updates: cfg.max_stream_updates,
        };
        let mut wal = FrameWal::open(&path, &chain.key, wal_limits)?;
        let (durable_commit, budget_reached, mut captured_manifest_bytes, mut scope_parent_bytes) = {
            let _actor = self.chain_actors[&chain.key].lock().await;
            let store = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let refs = store.active_manifest_refs()?;
            let captured_bytes = crate::wal_segments::prune_captured_manifests(&path, &refs)?;
            let scope_parent_bytes = crate::wal_segments::prune_scope_parents(&path, &refs)?;
            let proof = if refs.is_empty() {
                None
            } else {
                let proof = store.recover_committed_wal()?;
                wal.commit_checkpoint(&proof)?;
                Some(proof)
            };
            let budget_reached = !wal.is_empty()
                && crate::wal_segments::rotation_needed(
                    cfg,
                    wal.len(),
                    &refs,
                    wal.retained_bytes() as u64,
                    crate::wal_segments::catalog_bytes(&path)?,
                )?;
            (proof, budget_reached, captured_bytes, scope_parent_bytes)
        };
        let recovered = wal.recovery_cursor();
        let interrupted_rotation = path
            .join("NATIVE_MANIFESTS")
            .try_exists()
            .map_err(|_| err("WAL_SEGMENT_READ"))?;
        let frame_only_pending = crate::wal_segments::frame_only_rotation_pending(&path)?;
        if interrupted_rotation || frame_only_pending || budget_reached {
            let _actor = self.chain_actors[&chain.key].lock().await;
            let code = if let Some(proof) = durable_commit.as_ref() {
                if frame_only_pending || proof.cursor != recovered {
                    return Err(err("WAL_SEGMENT_UNCOMMITTED_TAIL"));
                }
                "STREAM_WAL_SEGMENT_ROTATED"
            } else {
                if interrupted_rotation || recovered != WalCursor::start() {
                    return Err(err("SCOPE_COMMIT_PROOF_MISSING"));
                }
                "STREAM_FRAME_ONLY_SEGMENT_ROTATED"
            };
            drop(wal);
            self.rotate_stream_wal(chain, cfg, &path, durable_commit).await?;
            return Err(err(code));
        }
        let pending = wal.len().saturating_sub(recovered.sequence);
        let mut replay_records = 0;
        let mut projection_failed = false;
        // No old receipt is admitted as LIVE. Without durable parent/manifest
        // continuity, even a complete raw replay cannot restore online authority.
        if pending <= cfg.max_replay_records as u64 {
            wal.replay_from(&recovered, |record| {
                replay_records += 1;
                projection_failed |= decoder.project(&record, limits).is_err();
                Ok(())
            })?;
            if projection_failed {
                self.logger.event(
                    "warn",
                    "stream_replay_requires_head_first",
                    json!({"chain_key":chain.key}),
                );
            }
        }
        let generation = wal.generation();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| err("YELLOWSTONE_SESSION_CLOCK"))?
            .as_nanos();
        let session_id = prewarmed.as_ref().map(|candidate| candidate.session_id.clone()).unwrap_or_else(|| {
            self.source_session_id(cfg, format!("wal-{generation:016x}-{nonce:032x}-{:x}", std::process::id()))
        });
        let from = if try_replay && !projection_failed && pending <= cfg.max_replay_records as u64 {
            let store = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let last = store.persisted_snapshot()?.filter(|snapshot| {
                now_ms().saturating_sub(snapshot.reference.block.timestamp_ms)
                    <= self.config.config.baseline_age_ms(&chain.key)
                    && serde_json::from_str::<StreamEvidence>(&snapshot.source)
                        .is_ok_and(|evidence| evidence.bank_account_state.is_some())
            });
            if let Some(last) = last {
                let block = &last.reference.block;
                let proof = store.recover_committed_wal()?;
                if cfg.has_source(&proof.source_id)
                    && proof.bank.slot == block.number_or_slot
                    && proof.blockhash == block.hash
                    && !store.archive_handoffs()?
                        .contains_key(&crate::wal_segments::owner_segment_name(&proof))
                {
                    proof.bank.slot.checked_add(1)
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if !planned_handoff { self.stream_update(&chain.key, |s| {
            s.session_id = session_id.clone();
            s.wal_generation = generation;
            s.captured_cursor = wal.len();
            s.buffered_frames = 0;
            s.committed_cursor = recovered.sequence;
            s.source_sequence = 0;
            s.replay_records = replay_records;
            s.replay_sufficient = false;
            s.requested_from_slot = from;
            s.replay_first_available_slot = None;
        }); }
        let mut retained_estimate = wal.retained_bytes() as u64;
        let max_capture_bytes = cfg
            .archive_retention
            .as_ref()
            .map_or(cfg.max_wal_bytes as u64, |retention| retention.max_bytes);
        let writer = StreamWalWriter::open(wal, cfg.wal_ack_timeout_ms)?;
        let mut rotation = None;
        let result = async {
            let runtime = self.load_runtime_catalog(chain, cfg)?;
            let target_ids = runtime.tracked_pool_slots();
            let super::catalog_discovery::RuntimeCatalog { catalog, operator_identity, discovered, .. } = runtime;
            let identity = catalog.identity()?;
            let admitted = self.validate_admitted_catalog(chain, &catalog)?;
            let mut serving_target = self.scope_target(chain, &admitted, &target_ids)?;
            let expected_first = prewarmed.as_ref().map(|candidate| {
                Ok::<_, xone_domain::Error>((candidate.first_proof.manifest.bank.anchor().bank, xone_domain::hash(&candidate.first_proof.manifest)?))
            }).transpose()?;
            let mut handoff_head = None;
            let (mut subscription, mut native_request, mut prepared_frames) = if let Some(candidate) = prewarmed {
                if candidate.catalog_identity != identity || candidate.pool_ids != pool_ids(&serving_target)
                    || from != candidate.previous.block.number_or_slot.checked_add(1)
                    || self.stores[&chain.key].lock().map_err(|_| err("STATE_LOCK_POISONED"))?
                        .persisted_snapshot()?.is_none_or(|snapshot| snapshot.reference != candidate.previous)
                {
                    return Err(err("STREAM_PREWARM_ANCHOR_CHANGED"));
                }
                handoff_head = self.prefetch_handoff_head(
                    chain, &candidate.previous, &candidate.session_id, &candidate.first_bank,
                );
                (candidate.subscription, candidate.registration, candidate.frames)
            } else {
                let mut registration = None;
                let register = |effective_from_slot: Option<u64>| {
                    if defer_expired_replay && from.is_some() && effective_from_slot.is_none() {
                        return Err(err("STREAM_SOURCE_REPLAY_EXPIRED"));
                    }
                    registration = Some(SourceRegistration::open(
                        self, &serving_target, source, (&catalog, &identity), &session_id, effective_from_slot,
                    )?);
                    Ok(())
                };
                let token = read_optional_token(self, source)?;
                let transport = TransportConfig {
                    endpoint: source.endpoint.clone(),
                    source_id: source.source_id.clone(),
                    connect_timeout_ms: cfg.connect_timeout_ms,
                    idle_timeout_ms: cfg.idle_timeout_ms,
                    max_frame_bytes: cfg.max_frame_bytes,
                    allow_loopback_plaintext: source.allow_loopback_plaintext,
                };
                let subscription = tokio::select! {
                    biased;
                    _ = stop.changed() => { return Ok(()); }
                    result = Subscription::connect_finalized_registered(
                        transport, session_id.clone(), token.as_deref(), from, register,
                    ) => { result? }
                };
                (subscription, registration.ok_or_else(|| err("NATIVE_SOURCE_REQUEST_IO"))?, VecDeque::new())
            };
            // Subscribe has returned a gRPC response. Dialing or replaying
            // the local WAL alone cannot advance this milestone.
            self.scope_timing.subscribed(&chain.key);
            let (effective_from, first_available) = subscription.replay_window();
            let replay_expired = from.is_some() && effective_from.is_none();
            let from = effective_from;
            if !planned_handoff { self.stream_update(&chain.key, |s| {
                s.requested_from_slot = from;
                s.replay_first_available_slot = first_available;
            }); }
            let mut assembler: Option<StreamAssembler> = None;
            let mut assembly_scope = std::collections::BTreeSet::new();
            let mut proofs = BTreeMap::<BankId, PendingBank>::new();
            let mut intermediate_manifests = Vec::<crate::owner_scope::NativeManifestRef>::new();
            let mut intermediate_parents = Vec::new();
            let mut published_in_session = false;
            // Count only projected receipt payloads, once in cursor order. Frames
            // buffered during manifest I/O are counted on drain, not on capture.
            let mut session_payload_bytes = Some(0u64);
            let mut archived_catalog_bytes = None;
            let mut synced_capture_dirs = None;
            let mut replay_sufficient = false;
            let mut initial_parent = None;
            let mut initial_scope_transition = None;
            let mut expired_head_first_through = None;
            let mut prewarm_task: Option<ScopePrewarmTask> = None;
            let mut prewarm_retry = tokio::time::Instant::now();
            let mut prewarm_priority_target: Option<(String, Vec<String>)> = None;
            let mut last_priority_parent: Option<BlockRef> = None;
            let mut old_tail_clean = true;
            let mut finalized_block_deadline = None;
            // Only cursors are held here. The exact buffered frames already
            // belong to this source session in the same bounded WAL.
            let mut buffered = 0..0u64;
            let max_buffered = cfg.max_replay_records.min(cfg.max_stream_updates);
            // Keep the last published notice and the bounded set of pending
            // notices together across transport buffering and projection.
            let mut finalized_notices = BTreeMap::new();
            let max_notices = cfg.max_stream_slots.saturating_add(max_buffered).saturating_add(1);
            let bank_progress_window = Duration::from_millis(cfg.idle_timeout_ms.max(cfg.connect_timeout_ms));
            let mut bank_progress_deadline = tokio::time::Instant::now() + bank_progress_window;
            let has_failover = !cfg.failover_sources.is_empty();
            let mut refresh = tokio::time::interval(Duration::from_millis((native_request.ttl / 4).max(1)));
            refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let anchor = |proof: &VerifiedManifest,
                          record: &CapturedFrame,
                          stop: &tokio::sync::watch::Receiver<bool>,
                          remaining_native_bytes: u64,
                          scope_parent_bytes: &mut u64| {
                let parent_state = bank_account_state(&proof.parent.accounts, || check_account_state_stop(stop))?;
                let previous = self.stores[&chain.key]
                    .lock()
                    .map_err(|_| err("STATE_LOCK_POISONED"))?
                    .persisted_snapshot()?;
                let previous_evidence = previous.as_ref().and_then(|snapshot| {
                    serde_json::from_str::<StreamEvidence>(&snapshot.source).ok()
                });
                let mut scope_transition = None;
                if let Some((previous, old)) = previous.as_ref().zip(previous_evidence.as_ref()).filter(|(previous, old)| {
                    proof.manifest.version >= 2
                        && proof.parent.anchor.bank.slot == previous.reference.block.number_or_slot
                        && proof.parent.anchor.blockhash == previous.reference.block.hash
                        && from.is_none_or(|slot| proof.parent.anchor.bank.slot.checked_add(1) == Some(slot))
                        && old.operator_catalog_identity.as_ref().unwrap_or(&old.catalog_identity) == &operator_identity
                        && old.bank_account_state.as_ref().is_some_and(|old| old.scope_sha256 != parent_state.scope_sha256)
                }) {
                    match self.prove_replayed_scope(chain, cfg, &path, previous, old, proof, stop) {
                        Ok(transition) => scope_transition = Some(transition),
                        Err(error) if from.is_none() && matches!(error.0.as_str(),
                            "STREAM_SCOPE_TRANSITION_OLD_MANIFEST_UNAVAILABLE" | "STREAM_SCOPE_TRANSITION_OLD_CATALOG_UNAVAILABLE"
                                | "STREAM_SCOPE_TRANSITION_OLD_NATIVE_WRITES_REQUIRED"
                        ) => (),
                        Err(error) => return Err(error),
                    }
                }
                if scope_transition.is_none() {
                    check_parent_state(
                        previous.as_ref().map(|snapshot| &snapshot.reference),
                        previous_evidence.as_ref().and_then(|evidence| evidence.bank_account_state.as_ref()),
                        from,
                        &proof.parent.anchor,
                        &parent_state,
                    )?;
                }
                let mut assembler = StreamAssembler::new(limits)?;
                assembler.anchor_accounts(
                    proof.parent.clone(),
                    proof.parent_proof.clone(),
                    record.frame.sequence,
                    proof.scope.clone(),
                    record.wal_generation,
                )?;
                let scope_transition = if let Some(transition) = scope_transition {
                    let staged = crate::wal_segments::persist_scope_parent(
                        &path,
                        &transition.proof,
                        &transition.previous_manifest,
                        &transition.previous_catalog,
                        remaining_native_bytes.saturating_sub(proof.source_bytes as u64),
                    );
                    *scope_parent_bytes = match staged {
                        Err(error) if error.0 == "WAL_SCOPE_TRANSITION_PARENT_LIMIT"
                            && remaining_native_bytes == max_capture_bytes
                            && *scope_parent_bytes == 0 =>
                        {
                            return Err(err("STREAM_SCOPE_TRANSITION_PARENT_BUDGET"));
                        }
                        result => result?,
                    };
                    Some(transition.proof)
                } else {
                    None
                };
                Ok::<_, xone_domain::Error>((assembler, (proof.parent.anchor.clone(), parent_state), scope_transition))
            };
            'receive_session: loop {
                // Do not attribute a new transport or projection failure to the last frame.
                trace.slot = None;
                if *stop.borrow() {
                    return Ok(());
                }
                native_request.refresh()?;
                let runtime = self.same_operator_catalog(chain, cfg, &operator_identity)?;
                let desired_identity = runtime.catalog.identity()?;
                let desired = self.scope_target(chain, &runtime.catalog.chain(chain), &runtime.tracked_pool_slots())?;
                let desired_ids = pool_ids(&desired);
                let desired_scope = crate::rpc::required_scope(&desired)?.iter()
                    .map(|key| crate::bank_manifest::key(key)).collect::<Result<BTreeSet<_>>>()?;
                let scope_changed = desired_identity != identity || (assembler.is_some() && !desired_scope.is_subset(&assembly_scope));
                if !scope_changed || prewarm_task.as_ref().is_some_and(|task| task.identity != desired_identity || task.pool_ids != desired_ids) {
                    if prewarm_task.take().is_some() {
                        self.stream_update(&chain.key, |s| s.pending_scope_session = None);
                    }
                }
                if !scope_changed || prewarm_priority_target.as_ref().is_some_and(
                    |(identity, ids)| *identity != desired_identity || *ids != desired_ids,
                ) {
                    prewarm_priority_target = None;
                }
                if scope_changed {
                    if !published_in_session
                        || self.stream_status(&chain.key)?.phase == "AWAITING_STATIC_WINDOW"
                        || (!old_tail_clean && intermediate_manifests.len() >= cfg.max_stream_slots.saturating_sub(1))
                    {
                        return Err(err("STREAM_QUALIFIED_CATALOG_CHANGED"));
                    }
                    let prioritize = prewarm_priority_target.is_some();
                    let clean_boundary = old_tail_clean && proofs.is_empty()
                        && intermediate_manifests.is_empty() && buffered.is_empty()
                        && prepared_frames.is_empty()
                        && finalized_block_deadline.is_none()
                        && assembler.as_ref().is_some_and(StreamAssembler::ready);
                    if prewarm_task.is_none() && tokio::time::Instant::now() >= prewarm_retry
                        && (!prioritize || clean_boundary)
                    {
                        if !self.pending_scope_replay(chain, cfg)? {
                            return Err(err("STREAM_SCOPE_CHANGED"));
                        }
                        if let Ok(previous) = self.current(&chain.key) {
                            prewarm_priority_target = None;
                            let priority_deadline = if prioritize
                                && last_priority_parent.as_ref() != Some(&previous.reference.block)
                            {
                                let deadline = self.scope_priority_deadline(
                                    chain, cfg, &previous.reference, bank_progress_deadline,
                                );
                                if deadline.is_some() {
                                    last_priority_parent = Some(previous.reference.block.clone());
                                }
                                deadline
                            } else {
                                None
                            };
                            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                                .map_err(|_| err("YELLOWSTONE_SESSION_CLOCK"))?.as_nanos();
                            let candidate_session = self.source_session_id(cfg, format!(
                                "{}{generation:016x}-{nonce:032x}-{:x}",
                                xone_bank_source::SCOPE_WARM_PREFIX, std::process::id()
                            ));
                            let parser = self.clone();
                            let owner_chain = chain.clone();
                            let candidate_cfg = cfg.clone();
                            let candidate_source = source.clone();
                            let registration_session = candidate_session.clone();
                            let catalog = runtime.catalog.clone();
                            let handle = tokio::spawn(async move {
                                parser.prewarm_scope(&owner_chain, &candidate_cfg, &candidate_source, desired, catalog, previous.reference, registration_session).await
                            });
                            prewarm_task = Some(ScopePrewarmTask {
                                session_id: candidate_session,
                                identity: desired_identity,
                                pool_ids: desired_ids,
                                priority_deadline,
                                handle,
                            });
                            self.stream_update(&chain.key, |s| {
                                s.pending_scope_session = prewarm_task.as_ref().map(|task| task.session_id.clone());
                            });
                        }
                    }
                } else {
                    serving_target = desired;
                }
                let target = serving_target.clone();
                let buffered_sequence = buffered.next();
                if planned_handoff && !published_in_session && prepared_frames.is_empty() && buffered_sequence.is_none() {
                    return Err(err("STREAM_PREWARM_INCOMPLETE"));
                }
                let input = {
                    let capture = async {
                        if let Some(sequence) = buffered_sequence {
                            return writer.read_captured(sequence).await.map(StreamInput::Captured);
                        }
                        if let Some(frame) = prepared_frames.pop_front() {
                            return writer.capture(frame).await.map(StreamInput::Captured);
                        }
                        if let Some(task) = prewarm_task.as_mut().filter(|_| old_tail_clean && proofs.is_empty() && intermediate_manifests.is_empty()) {
                            if let Some(priority_deadline) = task.priority_deadline {
                                // The clean checkpoint is still serving. Wait without
                                // reading the old subscription or reserving its WAL.
                                let result = tokio::select! {
                                    biased;
                                    _ = tokio::time::sleep_until(priority_deadline) => Err(err("STREAM_PREWARM_PRIORITY_TIMEOUT")),
                                    result = &mut task.handle => result.unwrap_or_else(|_| Err(err("STREAM_PREWARM_WORKER"))),
                                };
                                return Ok(StreamInput::Prewarmed(result));
                            }
                            // Waiting on raw receive can be cancelled without sealing
                            // the WAL. Immediately capture any frame it returns.
                            let raw = tokio::select! {
                                biased;
                                result = &mut task.handle => return Ok(StreamInput::Prewarmed(result.unwrap_or_else(|_| Err(err("STREAM_PREWARM_WORKER"))))),
                                result = subscription.receive_raw_frame() => result?,
                            };
                            return writer.capture(raw).await.map(StreamInput::Captured);
                        }
                        subscription.capture_next(&writer).await.map(StreamInput::Captured)
                    };
                    tokio::pin!(capture);
                    let (deadline, reason) = stream_bank_deadline(finalized_block_deadline, bank_progress_deadline, has_failover);
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop.changed() => { return Ok(()); }
                            _ = tokio::time::sleep_until(deadline) => return Err(err(reason)),
                            _ = refresh.tick() => native_request.refresh()?,
                            result = &mut capture => break result?,
                        }
                    }
                };
                let record = match input {
                    StreamInput::Captured(record) => record,
                    StreamInput::Prewarmed(candidate) => {
                        prewarm_task = None;
                        let mut priority_after_loss = None;
                        let candidate = candidate.and_then(|candidate| {
                            if let Err(error) = self.check_prewarmed_scope(chain, cfg, &path, &candidate, stop) {
                                if error.0 == "STREAM_PREWARM_ANCHOR_CHANGED"
                                    && self.current(&chain.key).is_ok_and(|current| {
                                        old_stream_won_scope_race(&current.reference, &candidate)
                                    })
                                {
                                    priority_after_loss = Some((
                                        candidate.catalog_identity.clone(),
                                        candidate.pool_ids.clone(),
                                    ));
                                }
                                return Err(error);
                            }
                            let status = self.stream_status(&chain.key)?;
                            if status.captured_cursor.saturating_add(candidate.frames.len() as u64) > wal_limits.max_records as u64
                                || candidate.frames.iter().fold(retained_estimate, |n, frame| n.saturating_add(frame.protobuf.len() as u64 + 4096))
                                    > max_capture_bytes.min(wal_limits.max_total_bytes as u64)
                            {
                                return Err(err("STREAM_PREWARM_WAL_BUDGET"));
                            }
                            Ok(candidate)
                        });
                        match candidate {
                            Ok(candidate) => {
                                *next_connection = Some(candidate);
                                return Err(err("STREAM_SCOPE_PREWARMED"));
                            }
                            Err(error) => {
                                prewarm_priority_target = priority_after_loss;
                                self.stream_update(&chain.key, |s| s.pending_scope_session = None);
                                self.logger.event("warn", "stream_scope_prewarm_deferred", json!({"chain_key":chain.key,"error_code":error.0}));
                                prewarm_retry = tokio::time::Instant::now();
                                if prewarm_priority_target.is_none() {
                                    prewarm_retry += Duration::from_millis(cfg.reconnect_delay_ms);
                                }
                                continue 'receive_session;
                            }
                        }
                    }
                };
                if let Some(sequence) = buffered_sequence {
                    if record.cursor.sequence != sequence || record.wal_generation != generation
                        || record.frame.source.session_id != session_id
                        || record.frame.source.source_id != source.source_id
                    {
                        return Err(err("STREAM_BUFFERED_FRAME_IDENTITY"));
                    }
                } else {
                    retained_estimate = retained_estimate.saturating_add(record.frame.protobuf.len() as u64 + 4096);
                }
                self.stream_update(&chain.key, |s| {
                    s.captured_cursor = s.captured_cursor.max(record.cursor.sequence);
                    s.source_sequence = s.source_sequence.max(record.frame.sequence);
                    s.buffered_frames = buffered.end - buffered.start;
                });
                // The only projector input comes from a durable live ACK.
                let event = decoder.project(&record, limits)?;
                trace.slot = event.bank().map(|bank| bank.slot);
                session_payload_bytes = session_payload_bytes
                    .and_then(|n| n.checked_add(record.frame.protobuf.len() as u64));
                if let YellowstoneEvent::Slot(notice) = &event {
                    if notice.status == SlotStatus::Finalized {
                        remember_finalized_notice(&mut finalized_notices, notice, max_notices)?;
                    }
                }
                if buffered_sequence.is_none() {
                    subscription.respond_to_ping(&record)
                        .inspect_err(|e| decoder.record(&record, limits, &e.0))?;
                }
                let requested_accounts = crate::rpc::required_scope(&target)?;
                let requested_scope = requested_accounts.iter()
                    .map(|id| crate::bank_manifest::key(id)).collect::<Result<std::collections::BTreeSet<_>>>()?;
                if assembler.is_some() && !requested_scope.is_subset(&assembly_scope) {
                    // Scope expansion requires a new native request/session and
                    // a newly completed bank. Never reuse a smaller proof.
                    return Err(err("STREAM_SCOPE_CHANGED"));
                }
                let requested_accounts=serde_json::to_value(requested_accounts)
                    .map_err(|_|err("NATIVE_SOURCE_REQUEST_IO"))?;
                if native_request.body["scope_accounts"] != requested_accounts {
                    native_request.body["scope_accounts"]=requested_accounts;
                    native_request.body["expires_ms"]=json!(0);
                    native_request.refresh()?;
                }
                let bank = event.bank().cloned();
                if let Some(bank) = bank {
                    old_tail_clean = false;
                    self.stream_update(&chain.key, |s| {
                        s.received_bank_slot = s.received_bank_slot.max(Some(bank.slot));
                    });
                    let head_first = assembler.is_none() && from.is_none();
                    if head_first && expired_head_first_through.is_some_and(|slot| bank.slot <= slot) {
                        continue 'receive_session;
                    }
                    if !published_in_session
                        && from.is_some_and(|from| bank.slot.saturating_sub(from) >= cfg.max_replay_slots)
                    {
                        return Err(err("STREAM_REPLAY_WINDOW_INSUFFICIENT"));
                    }
                    if !proofs.contains_key(&bank) {
                        if proofs.len() + intermediate_manifests.len() >= cfg.max_stream_slots {
                            return Err(err("BANK_MANIFEST_WINDOW_LIMIT"));
                        }
                        let filename = format!(
                            "{}-{}-{}.json",
                            record.frame.source.session_id, bank.slot, bank.bank_id
                        );
                        let manifest_dir = self.config.resolve(&source.manifest_directory);
                        let path = manifest_dir.join(filename);
                        let replay_anchor = !published_in_session && from.is_some();
                        let (manifest_budget, manifest_timeout) = if replay_anchor {
                            (cfg.connect_timeout_ms, "STREAM_REPLAY_NATIVE_MANIFEST_TIMEOUT")
                        } else {
                            (cfg.connect_timeout_ms.min(cfg.idle_timeout_ms), "STREAM_NATIVE_MANIFEST_TIMEOUT")
                        };
                        let manifest_deadline = tokio::time::Instant::now()
                            + Duration::from_millis(manifest_budget);
                        let (mut proof_deadline, mut proof_timeout) = match stream_bank_deadline(finalized_block_deadline, bank_progress_deadline, has_failover) {
                            (deadline, reason) if deadline <= manifest_deadline => (deadline, reason),
                            _ => (manifest_deadline, manifest_timeout),
                        };
                        let mut awaiting = false;
                        let mut skip_expired_anchor = |proof: &VerifiedManifest| {
                            if !head_first
                                || now_ms().saturating_sub(proof.manifest.timestamp_ms)
                                    <= self.config.config.baseline_age_ms(&chain.key)
                            {
                                return false;
                            }
                            // The exact frames stay in the WAL. Only HEAD_FIRST
                            // can abandon these banks before selecting its anchor.
                            expired_head_first_through = Some(proof.manifest.bank.slot);
                            self.stream_update(&chain.key, |s| {
                                s.phase = "AWAITING_FRESH_BANK".into();
                                s.last_error = "BANK_MANIFEST_STALE".into();
                            });
                            true
                        };
                        let mut waiting_proof = None;
                        let mut proof = 'manifest: loop {
                            if waiting_proof.is_none() {
                                waiting_proof = match BankManifest::load_live(
                                    &path, cfg, &target, &catalog, &record.frame.source, &bank,
                                ) {
                                    Ok(proof) => Some(proof),
                                    Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" && !(planned_handoff && !published_in_session) => None,
                                    Err(error) => return Err(error),
                                };
                            }
                            if tokio::time::Instant::now() >= proof_deadline {
                                return Err(err(proof_timeout));
                            }
                            let replay_parent = from
                                .filter(|_| assembler.is_none())
                                .and_then(|slot| slot.checked_sub(1));
                            if let Some(proof) = waiting_proof.take() {
                                if skip_expired_anchor(&proof) {
                                    continue 'receive_session;
                                }
                                if replay_parent.is_none_or(|slot| proof.parent.anchor.bank.slot <= slot) {
                                    break proof;
                                }
                                waiting_proof = Some(proof);
                            }
                            if let Some(parent_slot) = replay_parent {
                                for (_, notice) in finalized_notices.range((Excluded(parent_slot), Unbounded)) {
                                    let candidate = &notice.bank;
                                    if candidate.slot - parent_slot - 1 >= cfg.max_replay_slots {
                                        break;
                                    }
                                    if notice.parent_slot != Some(parent_slot) {
                                        continue;
                                    }
                                    if *stop.borrow() || tokio::time::Instant::now() >= proof_deadline {
                                        break;
                                    }
                                    let candidate_path = manifest_dir.join(format!(
                                        "{}-{}-{}.json", session_id, candidate.slot, candidate.bank_id
                                    ));
                                    let anchor_proof = match BankManifest::load_live(
                                        &candidate_path, cfg, &target, &catalog, &record.frame.source, candidate,
                                    ) {
                                        Ok(proof) => proof,
                                        Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" => continue,
                                        Err(error) => return Err(error),
                                    };
                                    if tokio::time::Instant::now() >= proof_deadline {
                                        return Err(err(proof_timeout));
                                    }
                                    if anchor_proof.parent.anchor.bank.slot != parent_slot {
                                        return Err(err("STREAM_FINALIZED_PARENT_CONFLICT"));
                                    }
                                    let held_bytes = waiting_proof.as_ref().map_or(0, |proof| proof.retained_bytes);
                                    if anchor_proof.retained_bytes.checked_add(held_bytes)
                                        .is_none_or(|bytes| bytes > cfg.max_stream_bytes)
                                    {
                                        return Err(err("BANK_MANIFEST_WINDOW_LIMIT"));
                                    }
                                    // Initialize at the first held cursor. All frames are
                                    // still projected in their original durable order.
                                    let (new_assembler, evidence, transition) = anchor(
                                        &anchor_proof, &record, stop,
                                        max_capture_bytes.saturating_sub(captured_manifest_bytes), &mut scope_parent_bytes,
                                    )?;
                                    assembly_scope = anchor_proof.scope;
                                    initial_parent = Some(evidence);
                                    initial_scope_transition = transition;
                                    assembler = Some(new_assembler);
                                    if let Some(proof) = waiting_proof.take() {
                                        break 'manifest proof;
                                    }
                                    break;
                                }
                            }
                            // HEAD_FIRST can start assembling from any proven
                            // buffered anchor. The newest notice can still be
                            // waiting for a manifest while its parent is ready.
                            if head_first {
                                for (_, notice) in finalized_notices.range((Excluded(bank.slot), Unbounded)).rev() {
                                    if *stop.borrow() {
                                        return Ok(());
                                    }
                                    if tokio::time::Instant::now() >= proof_deadline {
                                        return Err(err(proof_timeout));
                                    }
                                    let later = &notice.bank;
                                    let later_path = manifest_dir.join(
                                        format!("{}-{}-{}.json", session_id, later.slot, later.bank_id),
                                    );
                                    let later_proof = match BankManifest::load_live(
                                        &later_path, cfg, &target, &catalog, &record.frame.source, later,
                                    ) {
                                        Ok(proof) => proof,
                                        Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" => continue,
                                        Err(error) => return Err(error),
                                    };
                                    if tokio::time::Instant::now() >= proof_deadline {
                                        return Err(err(proof_timeout));
                                    }
                                    if skip_expired_anchor(&later_proof) {
                                        continue 'receive_session;
                                    }
                                    require_fresh(self, chain, later_proof.manifest.timestamp_ms)?;
                                    for sequence in buffered.clone() {
                                        let queued = tokio::select! {
                                            biased;
                                            _ = stop.changed() => return Ok(()),
                                            _ = tokio::time::sleep_until(proof_deadline) => return Err(err(proof_timeout)),
                                            result = writer.read_captured(sequence) => result?,
                                        };
                                        if decoder.project(&queued, limits)?.bank() == Some(later) {
                                            buffered.start = sequence;
                                            continue 'receive_session;
                                        }
                                    }
                                    return Err(err("STREAM_BUFFERED_FRAME_IDENTITY"));
                                }
                            }
                            // Keep the same durable frame. A native manifest can arrive
                            // after either a live finalized frame or a replayed one.
                            if !awaiting {
                                self.stream_update(&chain.key, |s| {
                                    s.phase = "AWAITING_NATIVE_MANIFEST".into();
                                    s.last_error = "BANK_AUTHORITY_UNAVAILABLE".into();
                                });
                                if published_in_session {
                                    let _actor = self.chain_actors[&chain.key].lock().await;
                                    self.revoke_scope(&admitted).await?;
                                }
                                awaiting = true;
                            }
                            native_request.refresh()?;
                            let can_buffer = buffered.end - buffered.start < max_buffered as u64
                                && record.cursor.sequence.max(buffered.end.saturating_sub(1)) < wal_limits.max_records as u64
                                && retained_estimate.saturating_add(cfg.max_frame_bytes as u64 + 4096)
                                    <= max_capture_bytes.min(wal_limits.max_total_bytes as u64);
                            let raw = tokio::select! {
                                biased;
                                _ = stop.changed() => return Ok(()),
                                _ = tokio::time::sleep_until(proof_deadline) => return Err(err(proof_timeout)),
                                _ = tokio::time::sleep(Duration::from_millis(20)) => None,
                                result = subscription.receive_raw_frame(), if can_buffer => match result {
                                    Ok(raw) => Some(raw),
                                    Err(error) if error.0 == "YELLOWSTONE_IDLE_DEADLINE" => None,
                                    Err(error) => return Err(error),
                                },
                            };
                            if let Some(raw) = raw {
                                // Submit the already received bytes before
                                // observing cancellation or the proof deadline.
                                let captured = tokio::select! {
                                    biased;
                                    result = writer.capture(raw) => result?,
                                    _ = stop.changed() => return Ok(()),
                                    _ = tokio::time::sleep_until(proof_deadline) => return Err(err(proof_timeout)),
                                };
                                if tokio::time::Instant::now() >= proof_deadline {
                                    return Err(err(proof_timeout));
                                }
                                let sequence = captured.cursor.sequence;
                                if buffered.is_empty() {
                                    buffered.start = sequence;
                                } else if sequence != buffered.end {
                                    return Err(err("STREAM_BUFFERED_FRAME_SEQUENCE"));
                                }
                                buffered.end = sequence.checked_add(1).ok_or_else(|| err("STREAM_BUFFERED_FRAME_SEQUENCE"))?;
                                retained_estimate = retained_estimate.saturating_add(captured.frame.protobuf.len() as u64 + 4096);
                                self.stream_update(&chain.key, |s| {
                                    s.captured_cursor = sequence;
                                    s.source_sequence = captured.frame.sequence;
                                    s.buffered_frames = buffered.end - buffered.start;
                                });
                                match decoder.control(&captured, limits)? {
                                    Some(YellowstoneEvent::Heartbeat) => subscription.respond_to_ping(&captured)
                                        .inspect_err(|e| decoder.record(&captured, limits, &e.0))?,
                                    Some(YellowstoneEvent::Slot(slot)) if slot.status == SlotStatus::Finalized => {
                                        trace.slot = Some(slot.bank.slot);
                                        remember_finalized_notice(&mut finalized_notices, &slot, max_notices)?;
                                        trace.slot = Some(bank.slot);
                                        if slot.bank.slot > bank.slot {
                                            let boundary = *finalized_block_deadline.get_or_insert_with(|| {
                                                tokio::time::Instant::now() + Duration::from_millis(cfg.idle_timeout_ms)
                                            });
                                            if boundary < proof_deadline {
                                                proof_deadline = boundary;
                                                proof_timeout = "STREAM_FINALIZED_BLOCK_DEADLINE";
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        };
                        if !published_in_session {
                            if let Some((expected_bank, digest)) = &expected_first {
                                if &bank != expected_bank || &xone_domain::hash(&proof.manifest)? != digest {
                                    return Err(err("STREAM_PREWARM_MANIFEST_CHANGED"));
                                }
                            }
                        }
                        if proofs
                            .values()
                            .map(|pending| pending.proof.retained_bytes)
                            .sum::<usize>()
                            .checked_add(proof.retained_bytes)
                            .is_none_or(|n| n > cfg.max_stream_bytes)
                        {
                            return Err(err("BANK_MANIFEST_WINDOW_LIMIT"));
                        }
                        if !bank_is_fresh(self, chain, proof.manifest.timestamp_ms)? && !replay_anchor {
                            return Err(err("BANK_MANIFEST_STALE"));
                        }
                        if assembler.is_none() {
                            let (a, evidence, transition) = anchor(
                                &proof, &record, stop,
                                max_capture_bytes.saturating_sub(captured_manifest_bytes), &mut scope_parent_bytes,
                            )?;
                            initial_parent = Some(evidence);
                            initial_scope_transition = transition;
                            assembly_scope = proof.scope.clone();
                            assembler = Some(a);
                        }
                        let a = assembler.as_mut().ok_or_else(|| err("STREAM_ANCHOR"))?;
                        if !proof.manifest.skipped_slots.is_empty() {
                            a.prove_skipped(SkippedRangeProof {
                                source: record.frame.source.clone(),
                                parent: proof.manifest.parent.anchor(),
                                target: proof.manifest.bank.anchor(),
                                skipped_slots: proof.manifest.skipped_slots.clone(),
                            })?;
                        }
                        a.seal_native_versions(&record.frame.source,std::mem::take(&mut proof.native_writes))?;
                        a.seal_accounts(&record.frame.source, proof.completion.clone())?;
                        proofs.insert(bank, PendingBank {
                            proof,
                            receive_timestamp_ms: record.frame.receive_timestamp_ms,
                        });
                        *self.ingest_refs[&chain.key].lock().map_err(|_|err("SOURCE_REFS_LOCK"))? = proofs.values()
                            .flat_map(|pending|[pending.proof.manifest.bank.blockhash.clone(),pending.proof.manifest.parent.blockhash.clone()])
                            .chain(intermediate_manifests.iter().map(|reference| reference.blockhash.clone()))
                            .collect();
                    }
                }
                let Some(a) = assembler.as_mut() else {
                    continue;
                };
                a.admit_captured(&record, event)?;
                if proofs.values().map(|pending|pending.proof.retained_bytes).sum::<usize>().checked_add(a.usage().bytes).is_none_or(|n|n>cfg.max_stream_bytes){return Err(err("STREAM_COMBINED_BUFFER_LIMIT"));}
                if a.pending_barrier() && (!planned_handoff || published_in_session) {
                    self.stream_update(&chain.key, |s| s.phase = "ASSEMBLING_UNCERTAIN".into());
                }
                while let Some(committed) = a.commit_next()? {
                    trace.bank(committed.bank.slot, &committed.blockhash);
                    let PendingBank { proof, receive_timestamp_ms } = proofs
                        .remove(&committed.bank)
                        .ok_or_else(|| err("BANK_MANIFEST_REQUIRED"))?;
                    self.stream_update(&chain.key, |s| {
                        s.complete_bank_slot = Some(committed.bank.slot);
                    });
                    let filename = format!(
                        "{}-{}-{}.json",
                        record.frame.source.session_id, committed.bank.slot, committed.bank.bank_id
                    );
                    let (manifest_sha256, captured_bytes) = crate::wal_segments::persist_bank_manifest(
                        &mut synced_capture_dirs,
                        &path,
                        &filename,
                        &proof.manifest,
                        cfg.max_manifest_bytes,
                        max_capture_bytes.saturating_sub(captured_manifest_bytes).saturating_sub(scope_parent_bytes),
                    )?;
                    captured_manifest_bytes += captured_bytes;
                    let replay_waits_for_fresh_bank = from.is_some()
                        && !published_in_session
                        && !bank_is_fresh(self, chain, proof.manifest.timestamp_ms)?;
                    if replay_waits_for_fresh_bank {
                        self.stream_update(&chain.key, |s| {
                            s.phase = "AWAITING_FRESH_BANK".into();
                            s.last_error = "BANK_MANIFEST_STALE".into();
                        });
                    }
                    // Retain complete intermediate Banks for continuity. Only
                    // a fresh checkpoint covering the pending finalized
                    // boundary can reopen owner scope and reset the deadline.
                    if replay_waits_for_fresh_bank || !a.ready()
                        || finalized_notices.last_key_value().is_some_and(|(&slot, _)| slot > committed.bank.slot)
                    {
                        intermediate_parents.push(committed.parent.clone());
                        intermediate_manifests.push(crate::owner_scope::NativeManifestRef {
                            filename,
                            blockhash: committed.blockhash,
                            sha256: manifest_sha256,
                            bytes: proof.source_bytes as u64,
                            pool_ids: proof.pool_ids,
                            load_pool_ids: Vec::new(),
                            catalog_identity: identity.clone(),
                            scope_transition: None,
                        });
                        trace.complete(self, &chain.key, false);
                        continue;
                    }
                    let finalized_witness = if cfg.finalized_witness_rpc_urls.is_empty() {
                        None
                    } else {
                        if !planned_handoff || published_in_session {
                            self.stream_update(&chain.key, |s| s.phase = "AWAITING_FINALIZED_WITNESS".into());
                        }
                        let witness_budget = Duration::from_millis(cfg.connect_timeout_ms.min(cfg.idle_timeout_ms));
                        let witness_deadline = (tokio::time::Instant::now() + witness_budget)
                            .min(stream_bank_deadline(finalized_block_deadline, bank_progress_deadline, has_failover).0);
                        Some(tokio::select! {
                            biased;
                            _ = stop.wait_for(|closed| *closed) => return Ok(()),
                            result = self.rpc.finalized_bank_witness(
                                &cfg.finalized_witness_rpc_urls,
                                &chain.genesis_hash,
                                &committed,
                                witness_deadline,
                            ) => result?,
                        })
                    };
                    finalized_block_deadline = None;
                    if !planned_handoff || published_in_session {
                        self.stream_update(&chain.key, |s| s.phase = "VALIDATING_BANK".into());
                    }
                    let _actor = self.chain_actors[&chain.key].lock().await;
                    if *stop.borrow() {
                        return Ok(());
                    }
                    let latest = self.same_operator_catalog(chain, cfg, &operator_identity)?;
                    let latest_identity = latest.catalog.identity()?;
                    let mut target = target.clone();
                    if latest_identity != identity {
                        if !published_in_session {
                            return Err(err("STREAM_QUALIFIED_CATALOG_CHANGED"));
                        }
                        let mut healthy = Vec::new();
                        for pool in std::mem::take(&mut target.pools) {
                            if unchanged_pool(&pool, &latest.catalog)? {
                                healthy.push(pool);
                            }
                        }
                        target.pools = healthy;
                    }
                    let parent_account_state = if published_in_session {
                        None
                    } else if let Some((_, state)) = initial_parent.as_ref()
                        .filter(|(parent, _)| parent == &committed.parent)
                    {
                        Some(state.clone())
                    } else if proof.parent.anchor == committed.parent {
                        Some(bank_account_state(&proof.parent.accounts, || check_account_state_stop(stop))?)
                    } else {
                        None
                    };
                    let (opened_for_bank, account_state) = if self.control.get().is_some() {
                        let block = crate::rpc::committed_bank_block(
                            &chain.key, &committed, proof.manifest.timestamp_ms,
                        )?;
                        require_fresh(self, chain, block.timestamp_ms)?;
                        let state = bank_account_state(&committed.accounts, || check_account_state_stop(stop))?;
                        let opened = self.check_native_bank_floor(
                            chain, &block, &committed.parent, &intermediate_parents, |floor, source| {
                                if let Ok(previous) = serde_json::from_str::<StreamEvidence>(source) {
                                    check_finalized_bank_evidence(
                                        catalog.revision, &operator_identity, Some(&state), &previous,
                                        block == floor.block,
                                    )?;
                                    if let Some(parent_state) = &parent_account_state {
                                        check_parent_state(
                                            Some(floor), previous.bank_account_state.as_ref(), None,
                                            &committed.parent, parent_state,
                                        )?;
                                    }
                                }
                                Ok(())
                            },
                        ).await?;
                        (opened, Some(state))
                    } else {
                        (false, None)
                    };
                    let unavailable_static = self.observe_static_windows(
                        chain, cfg, &target, &latest_identity, &record.frame.source.source_id, &committed, finalized_witness.as_ref(),
                    )?;
                    target.pools.retain(|pool| !unavailable_static.contains(&pool.id));
                    crate::rpc::filter_discovered_pools(&mut target, &committed, proof.manifest.timestamp_ms, &discovered);
                    if target.pools.is_empty() {
                        self.revoke_scope(chain).await?;
                        if opened_for_bank {
                            // A cold candidate with no quotable scope must not
                            // hold the writer lease over another capable owner.
                            if let Some(pg) = self.control.get() {
                                let mut writer = self.writers[&chain.key].lock().await;
                                if let Some(mut temporary) = writer.take() {
                                    temporary.close(pg, &self.config).await;
                                }
                            }
                        }
                        intermediate_parents.push(committed.parent.clone());
                        intermediate_manifests.push(crate::owner_scope::NativeManifestRef {
                            filename,
                            blockhash: committed.blockhash,
                            sha256: manifest_sha256,
                            bytes: proof.source_bytes as u64,
                            pool_ids: proof.pool_ids,
                            load_pool_ids: Vec::new(),
                            catalog_identity: identity.clone(),
                            scope_transition: None,
                        });
                        finalized_notices.retain(|&slot, _| slot >= committed.bank.slot);
                        bank_progress_deadline = tokio::time::Instant::now() + bank_progress_window;
                        self.stream_update(&chain.key, |s| {
                            s.phase = "AWAITING_STATIC_WINDOW".into();
                        });
                        trace.complete(self, &chain.key, false);
                        continue;
                    }
                    let full=Arc::new(committed);
                    let material=ScopeMaterial{chain:admitted.clone(),bank:full,
                        intermediate_parents: std::mem::take(&mut intermediate_parents),
                        parent_account_state,receipt:record.clone(),timestamp_ms:proof.manifest.timestamp_ms,source:String::new(),session_payload_bytes};
                    let (mut snapshot, verified) = self.verified_scope(&target, material.clone())?;
                    let evidence = StreamEvidence {
                        version: 1,
                        kind: "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK".into(),
                        source_id: record.frame.source.source_id.clone(),
                        session_id: record.frame.source.session_id.clone(),
                        proto_commit: PROJECTION_SCHEMA_COMMIT.into(),
                        bank_id: material.bank.bank.bank_id,
                        wal_generation: record.wal_generation,
                        wal_cursor: record.cursor.sequence,
                        wal_record_sha256: record.cursor.record_sha256.clone(),
                        manifest_sha256,
                        manifest_bytes:proof.source_bytes as u64,
                        manifest_pool_ids: proof.pool_ids.clone(),
                        intermediate_manifests: std::mem::take(&mut intermediate_manifests),
                        bank_account_state: Some(match account_state {
                            Some(state) => state,
                            None => bank_account_state(
                                &material.bank.accounts, || check_account_state_stop(stop),
                            )?,
                        }),
                        finalized_witness,
                        catalog_revision: catalog.revision,
                        catalog_identity: identity.clone(),
                        operator_catalog_identity: (operator_identity != identity).then(|| operator_identity.clone()),
                        scope_transition: if published_in_session { None } else {
                            initial_scope_transition.clone()
                        },
                    };
                    snapshot.source =
                        serde_json::to_string(&evidence).map_err(|_| err("STREAM_EVIDENCE_ENCODING"))?;
                    require_fresh(self, chain, snapshot.reference.block.timestamp_ms)?;
                    snapshot.validate(&admitted.owner_service, admitted.assignment_version)?;
                    {
                        let store = self.stores[&chain.key]
                            .lock()
                            .map_err(|_| err("STATE_LOCK_POISONED"))?;
                        let previous = store.previous();
                        if let Some(previous) = &previous {
                            check_finalized_bank_position(
                                &snapshot.reference.block, &material.bank.parent, &material.intermediate_parents, &previous.block,
                            )?;
                        }
                        let durable = store.persisted_snapshot()?;
                        let durable_evidence = durable.as_ref().and_then(|previous| {
                            serde_json::from_str::<StreamEvidence>(&previous.source).ok()
                        });
                        let durable_account_state = durable_evidence.as_ref()
                            .and_then(|old| old.bank_account_state.as_ref());
                        if let Some(previous) = &durable {
                            if let Some(old) = &durable_evidence {
                                check_finalized_bank_evidence(
                                    evidence.catalog_revision, &operator_identity,
                                    evidence.bank_account_state.as_ref(), old,
                                    previous.reference.block == snapshot.reference.block,
                                )?;
                            }
                            snapshot.history_gaps.clone_from(&previous.history_gaps);
                            snapshot.history_gap_archive.clone_from(&previous.history_gap_archive);
                        }
                        if !published_in_session {
                            let (parent, parent_state) = initial_parent.as_ref()
                                .ok_or_else(|| err("STREAM_ANCHOR"))?;
                            if let Some(transition) = &initial_scope_transition {
                                if durable.as_ref().is_none_or(|snapshot| &snapshot.reference != transition.previous())
                                    || durable_evidence.as_ref().is_none_or(|evidence| evidence.manifest_sha256 != transition.previous_manifest_sha256())
                                {
                                    return Err(err("STREAM_SCOPE_TRANSITION_SOURCE_CHANGED"));
                                }
                            } else {
                                check_parent_state(
                                    durable.as_ref().map(|snapshot| &snapshot.reference),
                                    durable_account_state, from, parent, parent_state,
                                )?;
                            }
                            if from.is_some() || initial_scope_transition.is_some() {
                                // The assembler proved every link from the initial
                                // replay anchor, including complete intermediate
                                // banks that could not reopen quotes by themselves.
                                replay_sufficient = true;
                            } else {
                                let reason = if previous.is_none() {
                                    "HEAD_FIRST_CURRENT_BANK_BASELINE"
                                } else if replay_expired {
                                    "HEAD_FIRST_YELLOWSTONE_REPLAY_EXPIRED"
                                } else {
                                    "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN"
                                };
                                append_stream_gaps(
                                    &mut snapshot.history_gaps,
                                    previous.as_ref().map_or(0, |old| old.block.number_or_slot),
                                    &material,
                                    reason,
                                );
                            }
                        }
                    }
                    let catalog_bytes = match archived_catalog_bytes {
                        Some(bytes) => bytes,
                        None => {
                            let bytes = crate::wal_segments::persist_catalog(&path, &catalog, &identity)?;
                            archived_catalog_bytes = Some(bytes);
                            bytes
                        }
                    };
                    let mut material=material;material.source=snapshot.source.clone();
                    if !planned_handoff || published_in_session {
                        self.stream_update(&chain.key, |s| s.phase = "PUBLISHING_BANK".into());
                    }
                    let commit_timer = trace.commit_snapshot.start();
                    if self.commit_snapshot(&target, snapshot, false, Some(verified)).await? {
                        replay_sufficient = false;
                    }
                    drop(commit_timer);
                    *self.ingest_refs[&chain.key].lock().map_err(|_|err("SOURCE_REFS_LOCK"))? = proofs.values().flat_map(|pending|[pending.proof.manifest.bank.blockhash.clone(),pending.proof.manifest.parent.blockhash.clone()]).collect();
                    // Checkpoint belongs to the committed owner state. Failed or
                    // ambiguous checkpoints force revocation and a new session.
                    if !planned_handoff || published_in_session {
                        self.stream_update(&chain.key, |s| s.phase = "CHECKPOINTING_BANK".into());
                    }
                    let receipt_timer = trace.committed_wal.start();
                    let committed_wal=self.stores[&chain.key].lock().map_err(|_|err("STATE_LOCK_POISONED"))?.committed_wal()?;
                    if committed_wal.wal_generation != record.wal_generation
                        || committed_wal.session_id != record.frame.source.session_id
                    {
                        return Err(err("STREAM_WAL_COMMIT_SESSION_MISMATCH"));
                    }
                    drop(receipt_timer);
                    let checkpoint_timer = trace.checkpoint_committed.start();
                    writer.checkpoint_committed(committed_wal.clone()).await?;
                    drop(checkpoint_timer);
                    let finalize_timer = trace.finalize_publication.start();
                    finalized_notices.retain(|&slot, _| slot >= committed_wal.bank.slot);
                    if committed_wal.cursor == record.cursor {
                        self.certified
                            .lock()
                            .map_err(|_| err("SCOPE_CACHE_LOCK"))?
                            .insert(chain.key.clone(), material);
                    }
                    let transferred_scope = planned_handoff && !published_in_session;
                    published_in_session = true;
                    old_tail_clean = proofs.is_empty() && buffered.is_empty() && !a.pending_barrier();
                    bank_progress_deadline = tokio::time::Instant::now() + bank_progress_window;
                    let publish_timestamp_ms = now_ms();
                    let (native_refs, first_head, published_reference) = {
                        let store = self.stores[&chain.key].lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
                        // Bind only after the owner commit and WAL checkpoint. The
                        // writer may have reconciled the original snapshot reference.
                        let published = store.current_ref().map(|snapshot| snapshot.reference.clone());
                        let first = handoff_head.take().and_then(|pending| {
                            published.clone().map(|reference| (pending, reference))
                        });
                        (store.active_manifest_refs()?, first, published)
                    };
                    let should_rotate = buffered.is_empty() && proofs.is_empty()
                        && crate::wal_segments::rotation_needed(
                            cfg, record.cursor.sequence, &native_refs, retained_estimate, catalog_bytes,
                        )?;
                    self.stream_update(&chain.key, |s| {
                        // Set the gate under the same chain actor that protects
                        // the owner receipt so cached scope cannot supersede it.
                        s.phase = if should_rotate { "DRAIN_AND_MARK_UNCERTAIN" } else { "LIVE" }.into();
                        s.session_committed = true;
                        s.session_id = session_id.clone();
                        s.wal_generation = generation;
                        s.requested_from_slot = from;
                        s.replay_first_available_slot = first_available;
                        s.replay_records = replay_records;
                        if transferred_scope { s.pending_scope_session = None; }
                        s.replay_sufficient = replay_sufficient;
                        s.last_error.clear();
                        s.committed_cursor = committed_wal.cursor.sequence;
                        s.published_bank_slot = Some(committed_wal.bank.slot);
                        s.source_to_receive_ms = receive_timestamp_ms.checked_sub(proof.manifest.timestamp_ms);
                        s.receive_to_publish_ms = publish_timestamp_ms.checked_sub(receive_timestamp_ms);
                        s.catalog_identity = identity.clone();
                        if s.phase == "LIVE" {
                            s.last_live_publication = published_reference.clone().map(|reference| LivePublication {
                                reference,
                                session_id: s.session_id.clone(),
                                source_id: s.source_id.clone(),
                                wal_generation: s.wal_generation,
                                catalog_identity: s.catalog_identity.clone(),
                                epoch: *self.bank_signals[&chain.key].borrow(),
                            });
                        }
                        if let Some((pending, published)) = first_head {
                            self.publish_handoff_head(&chain.key, pending, s, published);
                        }
                    });
                    drop(finalize_timer);
                    trace.complete(self, &chain.key, true);
                    if should_rotate {
                        rotation=Some(committed_wal);return Err(err("STREAM_WAL_SEGMENT_ROTATED"));
                    }
                    if let Some(start) = first_qualification.take() {
                        if planned_handoff {
                            order.reset();
                        } else {
                            order.qualified(source_index, start.elapsed());
                        }
                    }
                    self.observe_published_scope(&chain.key);
                }
                if a.pending_barrier() {
                    // A ping keeps the transport open but cannot complete the pending Bank.
                    finalized_block_deadline.get_or_insert_with(|| {
                        tokio::time::Instant::now() + Duration::from_millis(cfg.idle_timeout_ms)
                    });
                    if published_in_session {
                        let _actor = self.chain_actors[&chain.key].lock().await;
                        self.revoke_scope(&admitted).await?;
                    }
                }
            }
        }.await;
        // Seal live visibility before any bounded drain wait: an unacknowledged
        // write may still finish durably, but can no longer sustain online scope.
        if next_connection.is_none() {
            self.stream_update(&chain.key, |s| {
                s.phase = "DRAIN_AND_MARK_UNCERTAIN".into();
                s.buffered_frames = 0;
            });
        }
        if let Err(error) = &result {
            // WAL close or rotation may replace the original fork or block error.
            trace.failure(self, &chain.key, &error.0);
            self.scope_timing.stream_failure(&chain.key, &error.0);
        }
        // Never open a replacement while the previous worker still owns RocksDB.
        writer.close().await?;
        self.ingest_refs[&chain.key]
            .lock()
            .map_err(|_| err("SOURCE_REFS_LOCK"))?
            .clear();
        let capacity_reached = result.as_ref().is_err_and(|error| {
            matches!(error.0.as_str(), "STREAM_WAL_CAPACITY" | "WAL_NATIVE_CAPTURE_CAPACITY" | "WAL_SCOPE_TRANSITION_PARENT_LIMIT")
        });
        if rotation.is_some() || capacity_reached {
            let _actor = self.chain_actors[&chain.key].lock().await;
            let proof = match rotation {
                Some(proof) => Some(proof),
                None => {
                    let store = self.stores[&chain.key]
                        .lock()
                        .map_err(|_| err("STATE_LOCK_POISONED"))?;
                    if store.active_manifest_refs()?.is_empty() {
                        None
                    } else {
                        Some(store.recover_committed_wal()?)
                    }
                }
            };
            let code = if proof.is_some() {
                "STREAM_WAL_SEGMENT_ROTATED"
            } else {
                "STREAM_FRAME_ONLY_SEGMENT_ROTATED"
            };
            self.rotate_stream_wal(chain, cfg, &path, proof).await?;
            return Err(err(code));
        }
        result
    }

    // The caller holds the chain actor and has closed the WAL writer.
    async fn rotate_stream_wal(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        path: &std::path::Path,
        proof: Option<crate::owner_scope::CommittedWal>,
    ) -> Result<()> {
        let (protected_sessions, pending_segments, native_refs) = {
            let store = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if store.prepared()?.is_some() {
                return Err(err("WAL_SEGMENT_OWNER_RECONCILE_REQUIRED"));
            }
            (
                store.protected_wal_sessions()?,
                store.archive_handoffs()?.into_keys().collect(),
                store.active_manifest_refs()?,
            )
        };
        let completed_refs = native_refs.clone();
        let native_directories = std::iter::once((&cfg.source_id, &cfg.manifest_directory))
            .chain(cfg.failover_sources.iter().map(|source| (&source.source_id, &source.manifest_directory)))
            .map(|(id, directory)| (id.clone(), self.config.resolve(directory)))
            .collect();
        let archive_path = path.to_path_buf();
        let (limits, max_segments, max_bytes) = wal_retention_limits(cfg);
        let chain_key = chain.key.clone();
        let unreadable = tokio::task::spawn_blocking(move || {
            let retention = crate::wal_segments::ArchiveRetention {
                protected_sessions: &protected_sessions,
                pending_segments: &pending_segments,
                max_segments,
                max_bytes,
            };
            if let Some(proof) = proof {
                crate::wal_segments::rotate(
                    &archive_path,
                    proof,
                    retention,
                    &native_directories,
                    &native_refs,
                )
            } else if native_refs.is_empty() {
                crate::wal_segments::rotate_frame_only(
                    &archive_path,
                    &chain_key,
                    limits,
                    retention,
                )
            } else {
                Err(err("WAL_FRAME_ONLY_UNCOMMITTED_REQUIRED"))
            }
        })
        .await
        .map_err(|_| err("WAL_SEGMENT_WORKER"))??;
        if unreadable != 0 {
            self.logger.event(
                "warn",
                "yellowstone_archive_inventory_unreadable",
                json!({"chain_key":chain.key,"retained_segments":unreadable}),
            );
        }
        if completed_refs.is_empty() {
            return Ok(());
        }
        self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .release_manifest_refs(&completed_refs)
    }
}
fn wal_retention_limits(cfg: &YellowstoneConfig) -> (FrameWalLimits, usize, u64) {
    let (max_segments, max_bytes) = cfg.archive_retention.as_ref()
        .map_or((cfg.max_stream_slots, cfg.max_wal_bytes as u64), |retention| {
            (retention.max_segments, retention.max_bytes)
        });
    let limits = FrameWalLimits {
        max_frame_bytes: cfg.max_frame_bytes,
        max_total_bytes: cfg.max_wal_bytes,
        max_records: cfg.max_wal_records,
    };
    (limits, max_segments, max_bytes)
}
fn failover_eligible(code: &str) -> bool {
    code.starts_with("YELLOWSTONE_")
        || code.starts_with("BANK_")
        || matches!(
            code,
            "NATIVE_SOURCE_REQUEST_IO"
                | "NATIVE_SOURCE_SHARED_LOCK_IO"
                | "STREAM_BANK_PROGRESS_DEADLINE"
                | "STREAM_FINALIZED_BLOCK_DEADLINE"
                | "STREAM_NATIVE_MANIFEST_TIMEOUT"
                | "STREAM_REPLAY_NATIVE_MANIFEST_TIMEOUT"
                | "STREAM_REPLAY_WINDOW_INSUFFICIENT"
                | "STREAM_REPLAY_PARENT_UNPROVEN"
                | "STREAM_REPLAY_PARENT_STATE_UNPROVEN"
                | "STREAM_FINALIZED_FORK"
                | "STREAM_FINALIZED_PARENT_CONFLICT"
                | "STREAM_FINALIZED_PARENT_STATE_CONFLICT"
                | "STREAM_FINALIZED_BANK_REGRESSION"
                | "STREAM_FINALIZED_BANK_STATE_CONFLICT"
                | "STREAM_FINALIZED_WITNESS_CONFLICT"
        )
}

fn remember_finalized_notice(
    notices: &mut BTreeMap<u64, SlotUpdate>,
    notice: &SlotUpdate,
    max_notices: usize,
) -> Result<()> {
    let slot = notice.bank.slot;
    if notice.parent_slot.is_none_or(|parent| parent >= slot) {
        return Err(err("STREAM_FINALIZED_PARENT_CONFLICT"));
    }
    if let Some(previous) = notices.get(&slot) {
        if previous.bank != notice.bank {
            return Err(err("STREAM_FINALIZED_FORK"));
        }
        if previous.parent_slot != notice.parent_slot {
            return Err(err("STREAM_FINALIZED_PARENT_CONFLICT"));
        }
        return Ok(());
    }
    if notices.len() >= max_notices {
        return Err(err("BANK_MANIFEST_WINDOW_LIMIT"));
    }
    notices.insert(slot, notice.clone());
    Ok(())
}

fn stream_bank_deadline(
    finalized: Option<tokio::time::Instant>,
    progress: tokio::time::Instant,
    has_failover: bool,
) -> (tokio::time::Instant, &'static str) {
    // A single source already has a fixed deadline once a finalized
    // boundary is pending. With a backup, preserve the earlier switch point.
    match finalized {
        Some(time) if !has_failover || time <= progress => (time, "STREAM_FINALIZED_BLOCK_DEADLINE"),
        _ => (progress, "STREAM_BANK_PROGRESS_DEADLINE"),
    }
}

fn old_stream_won_scope_race(current: &SnapshotRef, candidate: &PrewarmedScope) -> bool {
    let previous = &candidate.previous;
    current.block.chain_key == previous.block.chain_key
        && current.owner_service == previous.owner_service
        && current.owner_assignment_version == previous.owner_assignment_version
        && current.writer_epoch == previous.writer_epoch
        && current.canonical_epoch == previous.canonical_epoch
        && current.journal_seq > previous.journal_seq
        && (current.block == candidate.first_bank
            || current.block.number_or_slot > candidate.first_bank.number_or_slot)
}

fn check_parent_state(
    previous: Option<&SnapshotRef>,
    previous_state: Option<&BankAccountState>,
    replay_from: Option<u64>,
    parent: &BankAnchor,
    parent_state: &BankAccountState,
) -> Result<()> {
    let same_bank = previous.is_some_and(|old| {
        parent.bank.slot == old.block.number_or_slot && parent.blockhash == old.block.hash
    });
    if let Some(from) = replay_from {
        if !same_bank || parent.bank.slot.checked_add(1) != Some(from) {
            return Err(err("STREAM_REPLAY_PARENT_UNPROVEN"));
        }
    }
    if let Some(old) = previous_state.filter(|old| same_bank && old.scope_sha256 == parent_state.scope_sha256) {
        if old.state_sha256 != parent_state.state_sha256 {
            return Err(err("STREAM_FINALIZED_PARENT_STATE_CONFLICT"));
        }
    } else if replay_from.is_some() {
        return Err(err("STREAM_REPLAY_PARENT_STATE_UNPROVEN"));
    }
    Ok(())
}

fn check_account_state_stop(stop: &tokio::sync::watch::Receiver<bool>) -> Result<()> {
    if *stop.borrow() {
        return Err(err("STREAM_ACCOUNT_STATE_CANCELLED"));
    }
    Ok(())
}

fn bank_is_fresh(parser: &Parser, chain: &Chain, timestamp: u64) -> Result<bool> {
    let now = now_ms();
    if timestamp > now.saturating_add(30000) {
        return Err(err("BANK_MANIFEST_STALE"));
    }
    Ok(now.saturating_sub(timestamp) <= parser.config.config.baseline_age_ms(&chain.key))
}

pub(super) fn require_fresh(parser: &Parser, chain: &Chain, timestamp: u64) -> Result<()> {
    if bank_is_fresh(parser, chain, timestamp)? {
        Ok(())
    } else {
        Err(err("BANK_MANIFEST_STALE"))
    }
}
fn pool_ids(chain: &Chain) -> Vec<String> {
    chain.pools.iter().map(|pool| pool.id.clone()).collect()
}

fn unchanged_pool(pool: &xone_config::PoolConfig, catalog: &AdmittedCatalog) -> Result<bool> {
    let Some(latest) = catalog.pools.iter().find(|latest| latest.id == pool.id) else {
        return Ok(false);
    };
    Ok(xone_domain::hash(latest)? == xone_domain::hash(pool)?)
}

fn check_unchanged_pools(chain: &Chain, catalog: &AdmittedCatalog) -> Result<()> {
    for pool in &chain.pools {
        if !unchanged_pool(pool, catalog)? {
            return Err(err("STREAM_OWNER_EVIDENCE_CHANGED"));
        }
    }
    Ok(())
}

pub(super) fn read_optional_token(parser: &Parser, source: &YellowstoneSourceConfig) -> Result<Option<String>> {
    use std::io::Read;
    let Some(path) = &source.token_file else {
        return Ok(None);
    };
    let file = std::fs::File::open(parser.config.resolve(path))
        .map_err(|_| err("YELLOWSTONE_TOKEN_FILE"))?;
    let meta = file.metadata().map_err(|_| err("YELLOWSTONE_TOKEN_FILE"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(err("YELLOWSTONE_TOKEN_PERMISSIONS"));
        }
    }
    if !meta.is_file() || meta.len() > 4096 {
        return Err(err("YELLOWSTONE_TOKEN_FILE"));
    }
    let mut value = String::new();
    file.take(4097)
        .read_to_string(&mut value)
        .map_err(|_| err("YELLOWSTONE_TOKEN_FILE"))?;
    let value = value.trim();
    if value.is_empty() || value.len() > 4096 {
        return Err(err("YELLOWSTONE_TOKEN_FILE"));
    }
    Ok(Some(value.into()))
}

#[cfg(test)]
#[test]
fn a_skip_proof_cannot_cross_or_replace_a_finalized_bank() {
    let previous = BlockRef {
        chain_key: "solana:localnet".into(),
        number_or_slot: 100,
        hash: "finalized".into(),
        parent_hash: "earlier".into(),
        timestamp_ms: 1000,
    };
    for (slot, hash) in [(99, "earlier"), (100, "fork"), (100, "finalized")] {
        let parent = BankAnchor {
            bank: BankId { slot, bank_id: 7 },
            blockhash: hash.into(),
        };
        let block = BlockRef {
            number_or_slot: 103,
            hash: "next".into(),
            parent_hash: parent.blockhash.clone(),
            timestamp_ms: 2200,
            ..previous.clone()
        };
        let result = check_finalized_bank_position(&block, &parent, &[], &previous);
        let later = BankAnchor {
            bank: BankId { slot: 102, bank_id: 9 },
            blockhash: "later".into(),
        };
        let with_intermediate = check_finalized_bank_position(
            &BlockRef { parent_hash: later.blockhash.clone(), ..block },
            &later,
            std::slice::from_ref(&parent),
            &previous,
        );
        if hash == "finalized" {
            result.unwrap();
            with_intermediate.unwrap();
        } else {
            assert_eq!(result.unwrap_err().0, "STREAM_FINALIZED_PARENT_CONFLICT");
            assert_eq!(with_intermediate.unwrap_err().0, "STREAM_FINALIZED_PARENT_CONFLICT");
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn scope_replay_storage_error_blocks_sessions_until_repaired_or_stopped() {
    use std::task::{Context, Waker};

    let (cfg, path) = super::scope_tests::normal_yellowstone_config("replay-error");
    let parser = Parser::new(cfg).unwrap();
    let chain = &parser.config.config.chains[0];
    let key = &chain.key;
    let mut stream = parser.config.config.yellowstone[key].clone();
    let wal = crate::wal_segments::configured_wal_path(&parser.config, key);
    let snapshot = crate::owner_baseline::snapshot(now_ms());
    {
        let mut store = parser.stores[key].lock().unwrap();
        store.publish_baseline(snapshot.clone()).unwrap();
        store.db.put(b"online/current", b"invalid-json").unwrap();
    }
    for repair in [false, true] {
        stream.reconnect_delay_ms = if repair { 10 } else { 60_000 };
        let (stop, receiver) = tokio::sync::watch::channel(false);
        let mut sessions = Box::pin(parser.run_stream_sessions(chain, &stream, receiver));
        // Drive the uncontended session to its first backoff without a timing race.
        assert!(sessions
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        let status = parser.stream_status(key).unwrap();
        assert_eq!(status.last_error, "ROCKSDB_STATE_CORRUPT");
        assert_eq!(status.phase, "HEAD_FIRST_REQUIRED");
        assert!(!status.session_committed);
        assert!(status.session_id.is_empty());
        assert_eq!(parser.current(key).unwrap_err().0, "CHAIN_NOT_READY");
        assert!(!wal.exists());
        assert_eq!(
            parser.stores[key].lock().unwrap().db.get(b"online/current").unwrap().as_deref(),
            Some(b"invalid-json".as_slice()),
        );

        if repair {
            // Exercise a second failed probe, then restore a valid snapshot.
            // Reaching the missing catalog proves that normal setup resumed
            // without requiring a network port.
            let mut wrong_chain = snapshot.clone();
            wrong_chain.reference.block.chain_key = "solana:unknown".into();
            for (replacement, expected) in [
                (&wrong_chain, "BASELINE_WRONG_CHAIN"),
                (&snapshot, "BANK_AUTHORITY_UNAVAILABLE"),
            ] {
                let bytes = serde_json::to_vec(replacement).unwrap();
                parser.stores[key].lock().unwrap().db.put(b"online/current", bytes).unwrap();
                tokio::select! {
                    _ = &mut sessions => panic!("session exited before stop"),
                    _ = tokio::time::sleep(Duration::from_secs(15)) => panic!("missing {expected}"),
                    _ = async {
                        while parser.stream_status(key).unwrap().last_error != expected {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    } => {}
                }
                assert_eq!(wal.exists(), expected == "BANK_AUTHORITY_UNAVAILABLE");
            }
            assert!(!parser.pending_scope_replay(chain, &stream).unwrap());
            assert!(!parser.stream_status(key).unwrap().session_id.is_empty());
        }
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), sessions).await.unwrap();
        assert_eq!(parser.stream_status(key).unwrap().phase, "STOPPED");
    }
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[cfg(test)]
mod registration_tests {
    use super::*;

    #[test]
    fn failed_request_rename_cleans_temporary_file() {
        let directory =
            std::env::temp_dir().join(format!("xone-request-rename-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        for (session, shared) in [("session", false), ("session-gc1", true)]
            .into_iter()
            .filter(|(_, shared)| cfg!(unix) || !*shared)
        {
            let path = directory.join(format!("{session}.request"));
            std::fs::create_dir(&path).unwrap();
            let mut registration = SourceRegistration {
                path: path.clone(),
                body: json!({"expires_ms": 0}),
                ttl: 1000,
                retention_pin: shared.then(|| {
                    Arc::new(xone_bank_source::pin_shared_session(&directory, session).unwrap())
                }),
            };

            let result = registration.refresh();
            let temporary = path.with_extension("request.tmp");
            assert_eq!(result.unwrap_err().0, "NATIVE_SOURCE_REQUEST_IO");
            assert!(path.is_dir());
            assert_eq!(temporary.is_file(), !shared);
            assert_eq!(registration.body["expires_ms"], 0);
            if shared {
                std::fs::remove_dir(&path).unwrap();
                registration.refresh().unwrap();
                assert!(path.is_file());
            }
            drop(registration);
            assert!(!temporary.exists());
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn request_publication_and_renewals_keep_expected_mode() {
        use std::os::unix::fs::PermissionsExt;

        let directory =
            std::env::temp_dir().join(format!("xone-request-permissions-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let private_probe = directory.join("process-default-mode");
        std::fs::write(&private_probe, b"").unwrap();
        let default_mode = mode(&private_probe);

        for (session, shared) in [("session", false), ("session-gc1", true)] {
            let path = directory.join(format!("{session}.request"));
            let mut registration = SourceRegistration {
                path: path.clone(),
                body: json!({"expires_ms": 0}),
                ttl: 1000,
                retention_pin: shared.then(|| {
                    Arc::new(xone_bank_source::pin_shared_session(&directory, session).unwrap())
                }),
            };
            for sequence in 0..3 {
                let previous = (sequence > 0).then(|| std::fs::File::open(&path).unwrap());
                registration.body["expires_ms"] = json!(0);
                registration.body["sequence"] = json!(sequence);
                registration.refresh().unwrap();

                assert_eq!(mode(&path), if shared { 0o640 } else { default_mode });
                let current: Value =
                    serde_json::from_reader(std::fs::File::open(&path).unwrap()).unwrap();
                assert_eq!(current["sequence"], sequence);
                assert!(current["expires_ms"].as_u64().unwrap() > 0);
                assert!(!path.with_extension("request.tmp").exists());
                if let Some(previous) = previous {
                    let old: Value = serde_json::from_reader(previous).unwrap();
                    assert_eq!(old["sequence"], sequence - 1);
                }
            }
            drop(registration);
            assert!(!path.exists());
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}
