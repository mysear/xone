//! Owner-local history capability. All keys written here are history-only.
use crate::{history_runtime, store::Store};
use rocksdb::{WriteBatch, WriteOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    sync::{Arc, Mutex, MutexGuard, TryLockError},
};
use xone_domain::{err, hash, Gap, Result, Snapshot};
const KEY: &[u8] = b"history/queue-v1";
const REPAIR_KEY: &[u8] = b"history/queue-repair-v1";
const CHECKPOINT_KEY: &[u8] = b"history/queue-checkpoint-v1";
const DIAGNOSTIC_KEY: &[u8] = b"history/queue-diagnostic-v1";
const MAX_DIAGNOSTIC_BYTES: usize = 4096;
const REPAIR_CORRUPT: &[u8] = br#"{"version":1,"state":"REBUILD_PENDING","reason":"HISTORY_QUEUE_CORRUPT"}"#;
const REPAIR_ENCODING: &[u8] = br#"{"version":1,"state":"REBUILD_PENDING","reason":"HISTORY_ENCODING"}"#;
const RETRY_READ: &[u8] = br#"{"version":1,"state":"READ_RETRY_PENDING","reason":"HISTORY_READ"}"#;
#[path = "history_catalog.rs"]
mod history_catalog;
pub(crate) use history_catalog::CatalogSchedule;
const MAX_HISTORY_BATCH_BYTES: usize = 16 << 20;
const MAX_HISTORY_CONTROL_RESPONSE_BYTES: usize = 4 << 20;
const MAX_HISTORY_FULL_RESPONSE_BYTES: usize = MAX_HISTORY_BATCH_BYTES / 4 * 3;
// An additional page can add two edges, each with two 32-byte block
// identities in Base58, slot numbers, and JSON delimiters.
const PAGE_BOUNDARY_RESERVE_BYTES: u64 = 512;
const MAX_ARCHIVE_INDEX_BYTES: usize = 2048;
const PAGE_COMMIT_RESERVE_BYTES: u64 = PAGE_BOUNDARY_RESERVE_BYTES + MAX_ARCHIVE_INDEX_BYTES as u64;
const PAGE_PREFIX: &str = "history_replay/v1/";
const ARCHIVE_PREFIX: &str = "history_archive/v1/";
const ARCHIVE_INDEX_PREFIX: &str = "history_archive_index/v1/";
const ARCHIVE_SCAN_KEY: &[u8] = b"history/archive-scan-v1";
// Dataset hash, revision and slot range, with delimiters.
const PAGE_KEY_BYTES: usize = PAGE_PREFIX.len() + 64 + 1 + 20 + 1 + 20 + 1 + 20;
const MAX_ARCHIVE_SCAN_BYTES: usize = PAGE_KEY_BYTES + 80;
const RESTORE_EVIDENCE_PREFIX: &str = "history_restore_evidence/v1/";
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryLimits {
    pub max_jobs: usize,
    pub max_queue_bytes: usize,
    pub max_records: u64,
    pub max_history_bytes: u64,
    pub page_slots: u64,
    pub max_response_bytes: usize,
    pub max_batch_bytes: usize,
    pub lease_ms: u64,
    pub retry_min_ms: u64,
    pub retry_max_ms: u64,
    pub poll_ms: u64,
}
impl Default for HistoryLimits {
    fn default() -> Self {
        Self {
            max_jobs: 128,
            max_queue_bytes: 2 << 20,
            max_records: 4096,
            max_history_bytes: 64 << 20,
            page_slots: 128,
            max_response_bytes: MAX_HISTORY_FULL_RESPONSE_BYTES,
            max_batch_bytes: MAX_HISTORY_BATCH_BYTES,
            lease_ms: 30000,
            retry_min_ms: 250,
            retry_max_ms: 30000,
            poll_ms: 50,
        }
    }
}
impl HistoryLimits {
    pub(crate) fn response_limit(&self, method: &str, params: &serde_json::Value) -> usize {
        let maximum = if method == "getBlock" && params[1]["transactionDetails"] == "full" {
            // Base64 alone expands a full receipt by four bytes for every
            // three. A larger body could never fit the stored page budget.
            self.max_batch_bytes / 4 * 3
        } else {
            MAX_HISTORY_CONTROL_RESPONSE_BYTES
        };
        self.max_response_bytes.min(maximum)
    }

    pub fn validate(&self) -> Result<()> {
        if self.max_jobs == 0
            || self.max_jobs > 4096
            || self.max_queue_bytes < 4096
            || self.max_queue_bytes > 16 << 20
            || self.max_records == 0
            || self.max_history_bytes == 0
            || self.page_slots == 0
            || self.page_slots > 128
            || self.max_response_bytes == 0
            || self.max_response_bytes > MAX_HISTORY_FULL_RESPONSE_BYTES
            || self.max_batch_bytes < self.max_response_bytes
            || self.max_batch_bytes > MAX_HISTORY_BATCH_BYTES
            || self.lease_ms == 0
            || self.lease_ms > 300000
            || self.retry_min_ms == 0
            || self.retry_max_ms < self.retry_min_ms
            || self.poll_ms == 0
        {
            return Err(err("HISTORY_LIMITS"));
        }
        Ok(())
    }
}
#[derive(Clone)]
pub struct HistoryRegistration {
    pub chain_key: String,
    pub genesis_hash: String,
    pub source_fingerprint: String,
    pub enabled: bool,
    pub limits: HistoryLimits,
}
impl HistoryRegistration {
    pub fn new(
        chain: &str,
        genesis: &str,
        source: &str,
        enabled: bool,
        limits: HistoryLimits,
    ) -> Result<Self> {
        limits.validate()?;
        if chain.is_empty() || genesis.is_empty() {
            return Err(err("HISTORY_IDENTITY"));
        }
        Ok(Self {
            chain_key: chain.into(),
            genesis_hash: genesis.into(),
            source_fingerprint: Self::rpc_fingerprint(source)?,
            enabled,
            limits,
        })
    }

    pub(crate) fn rpc_fingerprint(source: &str) -> Result<String> {
        hash(&("public-solana-rpc-history-v1", source))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryDataset {
    pub chain_key: String,
    pub genesis_hash: String,
    pub scope_hash: String,
    pub decoder_hash: String,
    pub source_fingerprint: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryHead {
    pub slot: u64,
    pub hash: String,
    pub parent_hash: String,
    pub timestamp_ms: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum HistoryPhase {
    Pending,
    Running,
    Backoff,
    Complete,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryJob {
    pub id: String,
    pub from: u64,
    pub to: u64,
    pub next: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_slots: Option<u64>,
    pub phase: HistoryPhase,
    pub attempt: u64,
    #[serde(default)]
    pub consecutive_failures: u8,
    pub lease_until_ms: u64,
    pub due_ms: u64,
    pub last_error: String,
    pub claim_head: Option<HistoryHead>,
    pub bound_head: HistoryHead,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preferred_rpc_source_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deferred_rpc_source_fingerprint: Option<String>,
}
impl HistoryJob {
    fn pending(id: String, from: u64, to: u64, bound_head: HistoryHead) -> Self {
        Self {
            id,
            from,
            to,
            next: Some(from),
            page_slots: None,
            phase: HistoryPhase::Pending,
            attempt: 0,
            consecutive_failures: 0,
            lease_until_ms: 0,
            due_ms: 0,
            last_error: String::new(),
            claim_head: None,
            bound_head,
            preferred_rpc_source_fingerprint: None,
            deferred_rpc_source_fingerprint: None,
        }
    }

    fn claim_end(&self, from: u64, limit: u64) -> u64 {
        let width = self.page_slots.unwrap_or(limit).min(limit);
        self.to.min(from.saturating_add(width - 1))
    }

    fn unclaimed(&self) -> bool {
        self.phase == HistoryPhase::Pending && self.attempt == 0 && self.next == Some(self.from)
    }

    fn release_running_claim(&mut self) {
        if self.phase == HistoryPhase::Running {
            self.phase = if self.due_ms == 0 {
                HistoryPhase::Pending
            } else {
                HistoryPhase::Backoff
            };
            self.lease_until_ms = 0;
            self.claim_head = None;
        }
    }

    fn start_backoff(&mut self, reason: &str) {
        self.phase = HistoryPhase::Backoff;
        self.lease_until_ms = 0;
        self.claim_head = None;
        if reason != "HISTORY_HTTP_RETRY_AFTER" {
            self.consecutive_failures = (self.consecutive_failures + 1).min(16);
        }
        self.last_error = reason.chars().take(128).collect();
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryClaim {
    pub id: String,
    pub epoch: String,
    pub session: u64,
    pub attempt: u64,
    pub lease_until_ms: u64,
    pub dataset: HistoryDataset,
    pub canonical_revision: u64,
    pub from: u64,
    pub to: u64,
    pub head: HistoryHead,
    #[serde(default)]
    pub(crate) last_rpc_source_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preferred_rpc_source_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) deferred_rpc_source_fingerprint: Option<String>,
    #[serde(skip)]
    pub(crate) first_block_hint: Option<history_runtime::HistoryEdge>,
    #[serde(skip)]
    pub(crate) last_block_hint: Option<history_runtime::HistoryEdge>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RpcReceipt {
    pub method: String,
    pub params: serde_json::Value,
    #[serde(with = "crate::storage_bytes")]
    pub response: Vec<u8>,
}
impl RpcReceipt {
    pub(crate) fn encoded_body_len(&self) -> usize {
        self.response.len().div_ceil(3) * 4
    }

    pub(crate) fn encoded_len(&mut self) -> Result<usize> {
        let body_len = self.encoded_body_len();
        let response = std::mem::take(&mut self.response);
        // Serialize the actual fields with an empty body. The padded Base64
        // characters add no JSON escaping and their length is already known.
        let fields = serde_json::to_vec(self).map_err(|_| err("HISTORY_ENCODING"));
        self.response = response;
        Ok(fields?.len() + body_len)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryBlock {
    pub slot: u64,
    pub hash: String,
    pub parent_slot: u64,
    pub parent_hash: String,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub transactions: serde_json::Value,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryPage {
    pub dataset: HistoryDataset,
    pub canonical_revision: u64,
    pub history_epoch: String,
    pub verification: String,
    pub historical_accounts_complete: bool,
    pub skipped: Vec<Gap>,
    pub genesis_hash: String,
    pub source_fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_source_fingerprint: Option<String>,
    pub from: u64,
    pub to: u64,
    pub head: HistoryHead,
    pub produced: Vec<HistoryBlock>,
    pub raw: Vec<RpcReceipt>,
}

pub(crate) enum HistoryPageOrigin {
    Caller,
    Rpc {
        source_has_headroom: bool,
        deferred_slot: Option<u64>,
    },
}

#[derive(Clone)]
pub(crate) struct PreparedHistoryPage {
    catalog_requests: BTreeSet<String>,
    claim: HistoryClaim,
    to: u64,
    produced: usize,
    rpc_source_fingerprint: Option<String>,
    bytes: bytes::Bytes,
    page_sha256: String,
    left: history_runtime::HistoryEdge,
    right: history_runtime::HistoryEdge,
    can_widen: bool,
    defer_rpc_source: bool,
}

impl PreparedHistoryPage {
    pub(crate) fn fills_claim(&self) -> bool {
        self.to == self.claim.to
    }
}

impl HistoryPage {
    fn encode_for_commit(&self, limit: usize, cancelled: &impl Fn() -> bool) -> Result<Vec<u8>> {
        let mut writer = HistoryPageWriter {
            bytes: Vec::new(),
            limit,
            cancelled,
            failure: None,
        };
        serde_json::to_writer(&mut writer, self)
            .map_err(|_| err(writer.failure.unwrap_or("HISTORY_ENCODING")))?;
        Ok(writer.bytes)
    }

    fn can_add_observed_slot(
        &mut self,
        transferred: usize,
        stored: usize,
        budget: usize,
    ) -> Result<bool> {
        if self.produced.is_empty() {
            // An empty range gives no size sample for the next produced slot.
            return Ok(transferred <= budget / 3 && stored <= budget / 3);
        }
        let mut slot_costs = BTreeMap::new();
        for block in &self.produced {
            let header = serde_json::to_vec(block).map_err(|_| err("HISTORY_ENCODING"))?;
            slot_costs.insert(block.slot, (0usize, header.len() + 1));
        }
        for receipt in &mut self.raw {
            if receipt.method == "getBlock"
                && matches!(
                    receipt.params[1]["transactionDetails"].as_str(),
                    Some("full" | "signatures")
                )
            {
                let slot = receipt.params[0]
                    .as_u64()
                    .ok_or_else(|| err("HISTORY_BLOCK_HEADER"))?;
                let (wire, encoded) = slot_costs
                    .get_mut(&slot)
                    .ok_or_else(|| err("HISTORY_ENUMERATION_INCOMPLETE"))?;
                let params =
                    serde_json::to_vec(&receipt.params).map_err(|_| err("HISTORY_ENCODING"))?;
                *wire += receipt.response.len() + params.len();
                *encoded += receipt.encoded_len()? + 1;
            }
        }
        Ok(slot_costs.values().all(|(wire, encoded)| {
            transferred.saturating_add(*wire) <= budget && stored.saturating_add(*encoded) <= budget
        }))
    }

    /// Decode a stored page and check its transaction arrays against the
    /// retained full-block and signature responses, reconstructing omitted arrays.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_HISTORY_BATCH_BYTES {
            return Err(err("HISTORY_READ_BUDGET"));
        }
        let mut page = serde_json::from_slice(bytes).map_err(|_| err("HISTORY_CORRUPT"))?;
        history_runtime::materialize_transactions(&mut page, xone_observability::now_ms())?;
        Ok(page)
    }
}
struct HistoryPageWriter<'a, C> {
    bytes: Vec<u8>,
    limit: usize,
    cancelled: &'a C,
    failure: Option<&'static str>,
}

impl<C: Fn() -> bool> Write for HistoryPageWriter<'_, C> {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        let failure = if (self.cancelled)() {
            Some("HISTORY_CANCELLED")
        } else if chunk.len() > self.limit - self.bytes.len() {
            Some("HISTORY_PAGE_BUDGET")
        } else {
            None
        };
        if let Some(reason) = failure {
            self.failure = Some(reason);
            return Err(io::Error::other(reason));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryArchiveManifest {
    pub version: u32,
    pub dataset: HistoryDataset,
    pub canonical_revision: u64,
    pub from: u64,
    pub to: u64,
    pub page_sha256: String,
    pub page_bytes: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryArchiveReceipt {
    pub manifest: HistoryArchiveManifest,
    pub page_url: String,
    pub manifest_url: String,
    pub manifest_sha256: String,
}

impl HistoryArchiveReceipt {
    const MAX_STORED_BYTES: usize = 16 << 10;

    fn valid_content(&self) -> bool {
        let manifest = &self.manifest;
        manifest.version == 1
            && manifest.from <= manifest.to
            && (1..=MAX_HISTORY_BATCH_BYTES).contains(&manifest.page_bytes)
            && is_sha256(&manifest.page_sha256)
            && is_sha256(&self.manifest_sha256)
    }

    fn encode_stored(&self) -> Result<Vec<u8>> {
        if !self.valid_content() {
            return Err(err("HISTORY_ARCHIVE_IDENTITY"));
        }
        let bytes = serde_json::to_vec(self).map_err(|_| err("HISTORY_ENCODING"))?;
        if bytes.len() > Self::MAX_STORED_BYTES {
            return Err(err("HISTORY_ARCHIVE_IDENTITY"));
        }
        Ok(bytes)
    }

    fn decode_stored(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > Self::MAX_STORED_BYTES {
            return Err(err("HISTORY_CORRUPT"));
        }
        let receipt: Self = serde_json::from_slice(bytes).map_err(|_| err("HISTORY_CORRUPT"))?;
        if !receipt.valid_content() {
            return Err(err("HISTORY_CORRUPT"));
        }
        Ok(receipt)
    }

    fn same_content(&self, other: &Self) -> bool {
        self.manifest == other.manifest && self.manifest_sha256 == other.manifest_sha256
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryArchivePin {
    pub page_sha256: String,
    pub manifest_sha256: String,
}

impl HistoryArchivePin {
    pub(crate) fn validate(&self) -> Result<()> {
        if !is_sha256(&self.page_sha256) || !is_sha256(&self.manifest_sha256) {
            return Err(err("HISTORY_ARCHIVE_IDENTITY"));
        }
        Ok(())
    }
}

pub(crate) fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(crate) struct RestoreTarget {
    pub dataset: HistoryDataset,
    pub head: HistoryHead,
    epoch: String,
    revision: u64,
    records: u64,
}

impl RestoreTarget {
    pub(crate) fn accepts_revision(&self, incoming: u64) -> bool {
        accepts_restore_revision(self.revision, self.records, incoming)
    }
}

fn accepts_restore_revision(current: u64, records: u64, incoming: u64) -> bool {
    incoming == current || (records == 0 && incoming > current)
}

pub(crate) struct RestorePage {
    pub receipt: HistoryArchiveReceipt,
    pub archived_head_slot: u64,
    pub left: history_runtime::HistoryEdge,
    pub right: history_runtime::HistoryEdge,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreHeadWitness {
    pub opening_response_sha256: String,
    pub closing_response_sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreBlockWitness {
    pub slot: u64,
    pub block_hash: String,
    pub parent_slot: u64,
    pub parent_hash: String,
    pub block_height: Option<u64>,
    pub ordered_primary_signatures_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_projection_sha256: Option<String>,
    pub source_fingerprint: String,
    pub response_sha256: String,
}

pub(crate) struct RestoreProofs {
    pub checked_at_ms: u64,
    pub sources: BTreeMap<String, RestoreHeadWitness>,
    pub blocks: BTreeMap<u64, RestoreBlockWitness>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryRestoreEvidence {
    pub version: u32,
    pub manifest_sha256: String,
    pub page_sha256: String,
    pub finalized_head: HistoryHead,
    pub checked_at_ms: u64,
    pub sources: BTreeMap<String, RestoreHeadWitness>,
    pub blocks: Vec<RestoreBlockWitness>,
}

impl HistoryRestoreEvidence {
    const MAX_BYTES: usize = 128 << 10;

    fn validate(&self, receipt: &HistoryArchiveReceipt) -> Result<()> {
        if !matches!(self.version, 1 | 2)
            || self.manifest_sha256 != receipt.manifest_sha256
            || self.page_sha256 != receipt.manifest.page_sha256
            || self.finalized_head.slot <= receipt.manifest.to
            || self.checked_at_ms == 0
            || self.sources.is_empty()
            || self.sources.iter().any(|(source, witness)| {
                !is_sha256(source)
                    || !is_sha256(&witness.opening_response_sha256)
                    || !is_sha256(&witness.closing_response_sha256)
            })
            || self
                .blocks
                .windows(2)
                .any(|pair| pair[0].slot >= pair[1].slot)
            || self.blocks.iter().any(|block| {
                block.slot >= self.finalized_head.slot
                    || block.parent_slot > block.slot
                    || !self.sources.contains_key(&block.source_fingerprint)
                    || !is_sha256(&block.response_sha256)
                    || block
                        .ordered_primary_signatures_sha256
                        .as_deref()
                        .is_some_and(|digest| !is_sha256(digest))
                    || block
                        .transaction_projection_sha256
                        .as_deref()
                        .is_some_and(|digest| !is_sha256(digest))
                    || ((receipt.manifest.from..=receipt.manifest.to).contains(&block.slot)
                        && (block.ordered_primary_signatures_sha256.is_none()
                            || (self.version == 2 && block.transaction_projection_sha256.is_none())))
            })
        {
            return Err(err("HISTORY_RESTORE_EVIDENCE_IDENTITY"));
        }
        Ok(())
    }

    fn decode(bytes: &[u8], receipt: &HistoryArchiveReceipt) -> Result<Self> {
        if bytes.len() > Self::MAX_BYTES {
            return Err(err("HISTORY_RESTORE_EVIDENCE_IDENTITY"));
        }
        let evidence: Self = serde_json::from_slice(bytes).map_err(|_| err("HISTORY_CORRUPT"))?;
        evidence.validate(receipt)?;
        Ok(evidence)
    }
}

#[derive(Serialize)]
pub struct HistoryRestoreResult {
    pub restored: usize,
    pub canonical_revision: u64,
    pub covered_ranges: Vec<Gap>,
}

#[derive(Debug)]
pub(crate) struct HistoryArchiveCandidate {
    suffix: String,
    payload: bytes::Bytes,
    index: Option<Vec<u8>>,
    committed: Option<u64>,
}

impl HistoryArchiveCandidate {
    pub(crate) fn committed_slots(&self) -> Option<u64> {
        self.committed
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryArchiveIndex {
    manifest: HistoryArchiveManifest,
    edges: [history_runtime::HistoryEdge; 2],
}

pub(crate) struct HistoryArchiveSelection {
    pub pages: Vec<Result<HistoryArchiveCandidate>>,
    pub room_for_next_page: bool,
}

#[derive(Serialize, Deserialize)]
struct ArchiveScanCursor {
    after: String,
    remaining: u64,
}

pub(crate) struct HistoryArchivePage {
    suffix: String,
    pub payload: bytes::Bytes,
    pub manifest: HistoryArchiveManifest,
    edges: [history_runtime::HistoryEdge; 2],
    index: Option<Vec<u8>>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct State {
    version: u32,
    dataset: HistoryDataset,
    canonical_revision: u64,
    owner_canonical_epoch: u64,
    online_source_epoch: String,
    epoch: String,
    session: u64,
    head: HistoryHead,
    generation: u64,
    paused: bool,
    revoked: bool,
    enabled: bool,
    #[serde(default)]
    page_slots_hint: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_rpc_source_fingerprint: Option<String>,
    #[serde(default)]
    blocked_bytes_at: Option<u64>,
    jobs: BTreeMap<String, HistoryJob>,
    covered: Vec<Gap>,
    tail_from: u64,
    gap_sync_pending: bool,
    #[serde(default)]
    archive_replayed_through: u64,
    #[serde(default)]
    archive_replay_pending: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    rebuilding: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deferred_through: Option<u64>,
    records: u64,
    #[serde(default)]
    archived_records: u64,
    bytes: u64,
    last_error: String,
    source_status: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct HistoryStatus {
    pub dataset: Option<HistoryDataset>,
    pub dataset_hash: Option<String>,
    pub canonical_revision: u64,
    pub owner_canonical_epoch: u64,
    pub online_generation: u64,
    pub head: Option<HistoryHead>,
    pub revoked: bool,
    pub epoch: String,
    pub page_slots_hint: Option<u64>,
    pub last_rpc_source_fingerprint: Option<String>,
    pub jobs: Vec<HistoryJob>,
    pub covered_ranges: Vec<Gap>,
    pub missing_ranges: Vec<Gap>,
    pub coverage_policy: String,
    pub next_tail_to_enqueue: u64,
    pub gap_sync_pending: bool,
    pub backlog_slots: Option<u64>,
    pub records: u64,
    pub archived_records: u64,
    pub local_records: u64,
    pub bytes: u64,
    pub last_error: String,
    pub source_status: String,
    pub enabled: bool,
    pub paused: bool,
    pub history_independent: bool,
    pub historical_accounts_complete: bool,
    pub limits: HistoryLimits,
}
fn read(db: &Store) -> Result<Option<State>> {
    if let Some(reason) = repair_reason(db)? {
        return Err(err(reason));
    }
    read_queue(db)
}

fn repair_reason(db: &Store) -> Result<Option<&'static str>> {
    Ok(db.db.get_pinned(REPAIR_KEY).map_err(|_| err("HISTORY_READ"))?
        .map(|raw| match raw.as_ref() {
            RETRY_READ => "HISTORY_READ_RETRY_PENDING",
            REPAIR_ENCODING => "HISTORY_ENCODING_REBUILD_PENDING",
            _ => "HISTORY_CORRUPT_REBUILD_PENDING",
        }))
}

fn read_queue(db: &Store) -> Result<Option<State>> {
    #[cfg(test)]
    if db.history_fail_read {
        return Err(err("HISTORY_READ"));
    }
    let Some(bytes) = db.db.get_pinned(KEY).map_err(|_| err("HISTORY_READ"))? else {
        return Ok(None);
    };
    let limits = db.history_registration.as_ref().map(|r| &r.limits);
    if limits.is_some_and(|l| bytes.len() > l.max_queue_bytes) {
        return Err(err("HISTORY_RECONCILE_REQUIRED"));
    }
    let state: State =
        serde_json::from_slice(&bytes).map_err(|_| err("HISTORY_RECONCILE_REQUIRED"))?;
    validate_state(&state)?;
    if limits.is_some_and(|l| {
        state.jobs.len() > l.max_jobs
            || state.local_records() > l.max_records
            || state.bytes > l.max_history_bytes
    }) {
        return Err(err("HISTORY_RECONCILE_REQUIRED"));
    }
    Ok(Some(state))
}

impl State {
    fn local_records(&self) -> u64 {
        self.records - self.archived_records
    }

    fn quota_blocked(&self, limits: &HistoryLimits) -> bool {
        self.local_records() >= limits.max_records
            || self.bytes >= limits.max_history_bytes
            || self.blocked_bytes_at
                .is_some_and(|limit| limits.max_history_bytes <= limit)
    }

    fn update_archive_bytes(&mut self, retained: u64, limits: &HistoryLimits) {
        // Only net byte reclamation can reopen a blocked byte quota.
        if retained < self.bytes {
            self.blocked_bytes_at = None;
        }
        self.bytes = retained;
        if !self.quota_blocked(limits) {
            if self.last_error == "HISTORY_FACT_BUDGET" {
                self.last_error.clear();
            }
            if self.source_status == "QUOTA_PAUSED" {
                self.source_status = "PUBLIC_FINALIZED_TRANSACTIONS_ONLY".into();
            }
        }
    }

    fn next_claim_id(&self, now: u64) -> Option<String> {
        self.jobs
            .values()
            .filter(|job| {
                job.next.is_some()
                    && job.due_ms <= now
                    && (job.phase != HistoryPhase::Running || job.lease_until_ms <= now)
            })
            .min_by_key(|job| (job.next, job.from))
            .map(|job| job.id.clone())
    }

    fn oldest_deadline_retry(&self, now: u64) -> Option<&HistoryJob> {
        self.jobs
            .values()
            .filter(|job| job.next.is_some())
            .min_by_key(|job| (job.next, job.from))
            .filter(|job| {
                (job.phase != HistoryPhase::Running || job.lease_until_ms <= now)
                    && job.consecutive_failures == 1
                    && job.last_error == "HISTORY_SOURCE_DEADLINE"
            })
    }

    fn issue_claim(
        &mut self,
        id: String,
        now: u64,
        limits: &HistoryLimits,
    ) -> Result<HistoryClaim> {
        let job = self
            .jobs
            .get_mut(&id)
            .ok_or_else(|| err("HISTORY_RECONCILE_REQUIRED"))?;
        job.page_slots = job.page_slots.or(self.page_slots_hint);
        job.attempt = job
            .attempt
            .checked_add(1)
            .ok_or_else(|| err("HISTORY_ATTEMPT_OVERFLOW"))?;
        job.phase = HistoryPhase::Running;
        job.lease_until_ms = now
            .checked_add(limits.lease_ms)
            .ok_or_else(|| err("HISTORY_LEASE"))?;
        job.claim_head = Some(job.bound_head.clone());
        let from = job.next.ok_or_else(|| err("HISTORY_RECONCILE_REQUIRED"))?;
        Ok(HistoryClaim {
            id,
            epoch: self.epoch.clone(),
            session: self.session,
            attempt: job.attempt,
            lease_until_ms: job.lease_until_ms,
            dataset: self.dataset.clone(),
            canonical_revision: self.canonical_revision,
            from,
            to: job.claim_end(from, limits.page_slots),
            head: job.bound_head.clone(),
            last_rpc_source_fingerprint: self.last_rpc_source_fingerprint.clone(),
            preferred_rpc_source_fingerprint: job.preferred_rpc_source_fingerprint.clone(),
            deferred_rpc_source_fingerprint: job.deferred_rpc_source_fingerprint.clone(),
            first_block_hint: None,
            last_block_hint: None,
        })
    }

    fn split_claim_tail(
        &mut self,
        first: &HistoryClaim,
        limits: &HistoryLimits,
    ) -> Result<Option<String>> {
        let job = self
            .jobs
            .get(&first.id)
            .ok_or_else(|| err("HISTORY_RECONCILE_REQUIRED"))?;
        if first.to >= job.to || job.page_slots.is_none() || self.covered.is_empty() {
            return Ok(None);
        }
        let from = first.to + 1;
        let to = job.to;
        let id = hash(&(&self.dataset, self.canonical_revision, from, to))?;
        let mut tail = HistoryJob::pending(id.clone(), from, to, job.bound_head.clone());
        tail.page_slots = job.page_slots;
        // A preferred source was verified for this readable suffix. The
        // deferred hint belongs to the original cursor and stays there.
        tail.preferred_rpc_source_fingerprint = job.preferred_rpc_source_fingerprint.clone();
        if self.jobs.len() >= limits.max_jobs {
            let Some(completed) = self
                .jobs
                .values()
                .filter(|job| job.phase == HistoryPhase::Complete)
                .min_by_key(|job| job.from)
                .map(|job| job.id.clone())
            else {
                return Ok(None);
            };
            self.jobs.remove(&completed);
        }
        self.jobs
            .get_mut(&first.id)
            .ok_or_else(|| err("HISTORY_RECONCILE_REQUIRED"))?
            .to = first.to;
        if self.jobs.insert(id.clone(), tail).is_some() {
            return Err(err("HISTORY_RECONCILE_REQUIRED"));
        }
        Ok(Some(id))
    }
}

fn validate_state(state: &State) -> Result<()> {
    if state.version != 1
        || state.dataset.chain_key.is_empty()
        || state.dataset.genesis_hash.is_empty()
        || state.dataset.scope_hash.is_empty()
        || state.dataset.decoder_hash.is_empty()
        || state.dataset.source_fingerprint.is_empty()
        || state.epoch.is_empty()
        || state.online_source_epoch.is_empty()
        || state.head.hash.is_empty()
        || state.head.parent_hash.is_empty()
        || state.tail_from > state.head.slot
        || state.blocked_bytes_at == Some(0)
        || state
            .page_slots_hint
            .is_some_and(|width| !(1..=128).contains(&width))
        || state
            .last_rpc_source_fingerprint
            .as_deref()
            .is_some_and(|source| !is_sha256(source) || state.records == 0)
        || (state.records == 0 && state.bytes != 0)
        || (state.records != 0 && state.bytes == 0)
        || state.archived_records > state.records
        || state.covered.len() as u64 > state.records
    {
        return Err(err("HISTORY_RECONCILE_REQUIRED"));
    }
    let mut covered_to = None;
    for range in &state.covered {
        if range.from > range.to
            || range.to >= state.head.slot
            || covered_to.is_some_and(|previous| range.from <= previous)
        {
            return Err(err("HISTORY_RECONCILE_REQUIRED"));
        }
        covered_to = Some(range.to);
    }
    let mut pending = Vec::with_capacity(state.jobs.len());
    for (id, job) in &state.jobs {
        if id.is_empty()
            || job.id != *id
            || job.from > job.to
            || job.consecutive_failures > 16
            || job.to >= state.head.slot
            || job.to >= job.bound_head.slot
            || job.bound_head.slot > state.head.slot
            || job
                .page_slots
                .is_some_and(|width| !(1..=128).contains(&width))
            || job
                .next
                .is_some_and(|next| !(job.from..=job.to).contains(&next))
            || (job.phase == HistoryPhase::Complete) != job.next.is_none()
            || job
                .preferred_rpc_source_fingerprint
                .as_deref()
                .is_some_and(|source| job.next.is_none() || !is_sha256(source))
            || job
                .deferred_rpc_source_fingerprint
                .as_deref()
                .is_some_and(|source| job.next.is_none() || !is_sha256(source))
        {
            return Err(err("HISTORY_RECONCILE_REQUIRED"));
        }
        let valid_lease = if job.phase == HistoryPhase::Running {
            job.attempt > 0
                && job.lease_until_ms > 0
                && job.claim_head.as_ref() == Some(&job.bound_head)
        } else {
            job.lease_until_ms == 0 && job.claim_head.is_none()
        };
        if !valid_lease {
            return Err(err("HISTORY_RECONCILE_REQUIRED"));
        }
        if let Some(next) = job.next {
            pending.push((next, job.to));
        }
    }
    pending.sort_unstable();
    if pending.windows(2).any(|pair| pair[1].0 <= pair[0].1) {
        return Err(err("HISTORY_RECONCILE_REQUIRED"));
    }
    Ok(())
}

fn encode(s: &State, limits: &HistoryLimits) -> Result<Vec<u8>> {
    validate_state(s)?;
    let b = serde_json::to_vec(s).map_err(|_| err("HISTORY_ENCODING"))?;
    if s.jobs.len() > limits.max_jobs || b.len() > limits.max_queue_bytes {
        return Err(err("HISTORY_QUEUE_BUDGET"));
    }
    Ok(b)
}
fn write(db: &mut Store, batch: WriteBatch) -> Result<()> {
    if db.is_uncertain() || db.history_uncertain {
        return Err(err("HISTORY_REOPEN_REQUIRED"));
    }
    write_history_batch(db, batch)
}

fn write_history_batch(db: &mut Store, batch: WriteBatch) -> Result<()> {
    let mut options = WriteOptions::default();
    options.set_sync(true);
    #[cfg(test)]
    let fault = db.history_fail_write.take();
    #[cfg(not(test))]
    let fault = None;
    if fault == Some(false) || db.db.write_opt(batch, &options).is_err() || fault == Some(true) {
        db.history_uncertain = true;
        return Err(err("HISTORY_IO_OUTCOME_UNKNOWN"));
    }
    Ok(())
}
fn save(db: &mut Store, s: &State, limits: &HistoryLimits) -> Result<()> {
    let mut batch = WriteBatch::default();
    batch.put(KEY, encode(s, limits)?);
    let mut copy = s.clone();
    checkpoint(&mut batch, &mut copy)?;
    write(db, batch)
}

// Claim, renewal and cancellation change only the lease metadata. The
// pending interval checkpoint is unchanged, so avoid duplicating the full
// recovery envelope on those hot-path writes.
fn save_claim_state(
    db: &mut Store,
    s: &State,
    limits: &HistoryLimits,
    claim: &HistoryClaim,
    include_checkpoint: bool,
) -> Result<()> {
    let mut batch = WriteBatch::default();
    batch.put(KEY, encode(s, limits)?);
    if include_checkpoint {
        let mut copy = s.clone();
        checkpoint(&mut batch, &mut copy)?;
    }
    #[cfg(test)]
    if let Some(delay) = db.history_save_delay.take() {
        std::thread::sleep(delay);
    }
    // Keep the original fence at the durable write boundary. Encoding and
    // checkpoint construction may consume the remainder of the lease.
    if xone_observability::now_ms() >= claim.lease_until_ms {
        return Err(err("HISTORY_STALE_CLAIM"));
    }
    write(db, batch)
}

fn save_claim_metadata(db: &mut Store, s: &State, limits: &HistoryLimits) -> Result<()> {
    let mut batch = WriteBatch::default();
    batch.put(KEY, encode(s, limits)?);
    write(db, batch)
}
fn merge_covered(ranges: &mut Vec<Gap>, from: u64, to: u64) {
    ranges.push(Gap {
        from,
        to,
        reason: "PUBLIC_FINALIZED_TRANSACTIONS_META_RAW_V1".into(),
    });
    ranges.sort_by_key(|r| r.from);
    let mut merged: Vec<Gap> = Vec::new();
    for range in ranges.drain(..) {
        if let Some(last) = merged.last_mut() {
            if range.from <= last.to.saturating_add(1) {
                last.to = last.to.max(range.to);
                continue;
            }
        }
        merged.push(range);
    }
    *ranges = merged;
}

fn archived_neighbor_edge(
    db: &Store,
    page_prefix: &str,
    boundary: u64,
    previous_page: bool,
    now: u64,
) -> Result<history_runtime::HistoryEdge> {
    let search = format!("{page_prefix}{boundary:020}");
    let mut iter = db.db.raw_iterator();
    if previous_page {
        iter.seek_for_prev(search.as_bytes());
    } else {
        iter.seek(search.as_bytes());
    }
    iter.status().map_err(|_| err("HISTORY_READ"))?;
    let (key, bytes) = iter.item().ok_or_else(|| err("HISTORY_CORRUPT"))?;
    if !key.starts_with(page_prefix.as_bytes()) || bytes.len() > MAX_HISTORY_BATCH_BYTES {
        return Err(err("HISTORY_CORRUPT"));
    }
    let page = HistoryPage::decode(bytes)?;
    let expected_key = format!(
        "{PAGE_PREFIX}{}/{:020}/{:020}-{:020}",
        hash(&page.dataset)?, page.canonical_revision, page.from, page.to,
    );
    if key != expected_key.as_bytes()
        || page.from > page.to
        || page.to >= page.head.slot
        || (previous_page && page.to.checked_add(1) != Some(boundary))
        || (!previous_page && page.from != boundary)
    {
        return Err(err("HISTORY_CORRUPT"));
    }
    history_runtime::archived_edge(&page, !previous_page, now)
}

fn merge_boundary(
    stored: &history_runtime::HistoryEdge,
    observed: &history_runtime::HistoryEdge,
) -> Result<Option<history_runtime::HistoryEdge>> {
    if !stored.agrees_with(observed) {
        return Err(err("HISTORY_ADJACENT_PAGE_CONFLICT"));
    }
    if (stored.successor.is_none() && observed.successor.is_some())
        || (stored.successor_height.is_none() && observed.successor_height.is_some())
    {
        let mut merged = stored.clone();
        merged.successor = merged.successor.or_else(|| observed.successor.clone());
        merged.successor_height = merged.successor_height.or(observed.successor_height);
        Ok(Some(merged))
    } else {
        Ok(None)
    }
}

fn reconcile_restore_heights(
    pages: &mut [RestorePage],
    blocks: &BTreeMap<u64, RestoreBlockWitness>,
) -> Result<()> {
    let mut next: Option<(u64, history_runtime::HistoryEdge)> = None;
    for page in pages.iter_mut().rev() {
        let manifest = &page.receipt.manifest;
        let mut right = page.right.clone();
        if let Some((_, edge)) = next.as_ref().filter(|(from, _)| *from == manifest.to + 1) {
            if let Some(merged) = merge_boundary(&right, edge)? {
                right = merged;
            }
        }
        let count = blocks.range(manifest.from..=manifest.to).count();
        history_runtime::backfill_boundary_height(&right, &mut page.left, &mut page.right, count)?;
        next = Some((manifest.from, page.left.clone()));
    }
    let mut prior: Option<(u64, history_runtime::HistoryEdge)> = None;
    for page in pages {
        let manifest = &page.receipt.manifest;
        let mut left = page.left.clone();
        if let Some((_, edge)) = prior.as_ref().filter(|(end, _)| *end == manifest.from) {
            if let Some(merged) = merge_boundary(&left, edge)? {
                left = merged;
            }
        }
        let count = blocks.range(manifest.from..=manifest.to).count();
        history_runtime::extend_boundary_height(&left, &mut page.left, &mut page.right, count)?;
        prior = Some((manifest.to + 1, page.right.clone()));
    }
    Ok(())
}

fn prune_completed(s: &mut State, limits: &HistoryLimits) {
    while encode(s, limits).is_err() {
        let Some(id) = s
            .jobs
            .values()
            .filter(|j| j.phase == HistoryPhase::Complete)
            .min_by_key(|j| j.from)
            .map(|j| j.id.clone())
        else {
            break;
        };
        s.jobs.remove(&id);
    }
}
fn merge_slot_ranges(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (from, to) in ranges {
        if let Some(last) = merged.last_mut() {
            if from <= last.1.saturating_add(1) {
                last.1 = last.1.max(to);
                continue;
            }
        }
        merged.push((from, to));
    }
    merged
}

fn add_ranges(s: &mut State, gaps: &[Gap], limits: &HistoryLimits) -> Result<()> {
    // A declaration may include restored, overlapping or already queued
    // slots. Apply the job limit only when admitting an uncovered interval.
    let mut ranges = Vec::with_capacity(gaps.len());
    for gap in gaps {
        if gap.from > gap.to || gap.to >= s.head.slot {
            return Err(err("HISTORY_FUTURE_OR_RANGE"));
        }
        ranges.push((gap.from, gap.to));
    }
    let existing = merge_slot_ranges(
        s.jobs
            .values()
            .map(|j| (j.from, j.to))
            .chain(s.covered.iter().map(|r| (r.from, r.to)))
            .collect(),
    );
    let mut unclaimed_by_start = BTreeMap::new();
    let mut unclaimed_by_end = BTreeMap::new();
    let mut completed_by_start = BTreeMap::new();
    for job in s.jobs.values() {
        if job.unclaimed() {
            unclaimed_by_start.insert(job.from, job.id.clone());
            unclaimed_by_end.insert(job.to, job.id.clone());
        } else if job.phase == HistoryPhase::Complete {
            completed_by_start.insert(job.from, job.id.clone());
        }
    }
    for (from, to) in merge_slot_ranges(ranges) {
        let mut todo = Vec::new();
        let mut cursor = from;
        // Sweep the union of queued and covered intervals in height order.
        // Partially completed jobs can overlap the separate coverage index.
        let start = existing.partition_point(|&(_, end)| end < from);
        for &(old_from, old_to) in &existing[start..] {
            if old_from > to {
                break;
            }
            if cursor < old_from {
                todo.push((cursor, old_from - 1));
            }
            cursor = old_to + 1;
            if cursor > to {
                break;
            }
        }
        if cursor <= to {
            todo.push((cursor, to));
        }
        for (from, to) in todo {
            // Only untouched work can be rebound to the newer finalized head.
            // Keep the interval and anchor of any issued attempt intact.
            let before = from.checked_sub(1).and_then(|slot| unclaimed_by_end.get(&slot))
                .and_then(|id| s.jobs.get(id));
            let after = unclaimed_by_start.get(&(to + 1)).and_then(|id| s.jobs.get(id));
            let from = before.map_or(from, |job| job.from);
            let to = after.map_or(to, |job| job.to);
            let neighbors = [before, after].map(|job| job.map(|job| job.id.clone()));
            while neighbors.iter().all(Option::is_none) && s.jobs.len() >= limits.max_jobs {
                let Some((_, id)) = completed_by_start.pop_first() else {
                    // Earlier ranges in this ordered pass are already
                    // represented by a queued job or durable coverage.
                    s.tail_from = from;
                    return Err(err("HISTORY_QUEUE_BUDGET"));
                };
                s.jobs.remove(&id);
            }
            let id = hash(&(&s.dataset, s.canonical_revision, from, to))?;
            for neighbor in neighbors.into_iter().flatten() {
                if let Some(job) = s.jobs.remove(&neighbor) {
                    unclaimed_by_start.remove(&job.from);
                    unclaimed_by_end.remove(&job.to);
                }
            }
            unclaimed_by_start.insert(from, id.clone());
            unclaimed_by_end.insert(to, id.clone());
            s.jobs.insert(
                id.clone(),
                HistoryJob::pending(id, from, to, s.head.clone()),
            );
        }
    }
    Ok(())
}
// Baselines and the indexed Kafka ledger describe gaps, not leases, retry
// attempts, completed pages or the local finalized tail. Keep the coverage and
// quota counters atomic with page/receipt writes. Save only intervals for work
// in flight. Reissuing these intervals must never resurrect a prior lease.
fn checkpoint(batch: &mut WriteBatch, state: &mut State) -> Result<()> {
    let jobs = std::mem::take(&mut state.jobs);
    let pending = merge_slot_ranges(jobs.values()
        .filter_map(|job| job.next.map(|next| (next, job.to)))
        .collect());
    let encoded = serde_json::to_vec(&(&*state, pending));
    state.jobs = jobs;
    batch.put(CHECKPOINT_KEY, encoded.map_err(|_| err("HISTORY_ENCODING"))?);
    Ok(())
}

fn pending_intervals(state: &State) -> Vec<(u64, u64)> {
    merge_slot_ranges(
        state
            .jobs
            .values()
            .filter_map(|job| job.next.map(|next| (next, job.to)))
            .collect(),
    )
}

fn load_checkpoint(db: &Store, limits: &HistoryLimits) -> Result<Option<State>> {
    let Some(raw) = db.db.get_pinned(CHECKPOINT_KEY).map_err(|_| err("HISTORY_READ"))? else {
        return Ok(None);
    };
    if raw.len() > (16 << 20) + 16 {
        return Err(err("HISTORY_CHECKPOINT_INVALID"));
    }
    let (mut state, pending): (State, Vec<(u64, u64)>) =
        serde_json::from_slice(&raw).map_err(|_| err("HISTORY_CHECKPOINT_INVALID"))?;
    validate_state(&state)?;
    if !state.jobs.is_empty() || pending.len() > 4096 {
        return Err(err("HISTORY_CHECKPOINT_INVALID"));
    }
    let ranges: Vec<_> = pending.into_iter().map(|(from, to)| Gap {
        from, to, reason: String::new(),
    }).collect();
    add_ranges(&mut state, &ranges, limits)?;
    state.archive_replayed_through = 0;
    state.archive_replay_pending = false;
    state.page_slots_hint = None;
    state.last_error.clear();
    Ok(Some(state))
}

fn quarantine(db: &Store, batch: &mut WriteBatch) -> Result<()> {
    let bytes = db.db.get_pinned(KEY).map_err(|_| err("HISTORY_READ"))?
        .ok_or_else(|| err("HISTORY_READ"))?;
    // One bounded raw prefix, even for non-UTF8 input. Keep the old queue
    // untouched in the online batch. Only a validated worker rebuild replaces it.
    batch.put(DIAGNOSTIC_KEY, &bytes[..bytes.len().min(MAX_DIAGNOSTIC_BYTES)]);
    batch.put(REPAIR_KEY, REPAIR_CORRUPT);
    Ok(())
}

// Legacy queues may already be null and have no checkpoint. Inventory the
// retained pages in bounded turns, preserving global quotas without trusting
// any of them as proof of completion under the current owner identity.
const INVENTORY_KEY: &[u8] = b"history/queue-inventory-v1";
#[derive(Default, Serialize, Deserialize)]
struct Inventory {
    prefix: usize,
    after: String,
    revision: u64,
    records: u64,
    archived: u64,
    bytes: u64,
}

fn inventory(db: &Store, batch: &mut WriteBatch) -> Result<Option<Inventory>> {
    const PREFIXES: [&str; 5] = [
        PAGE_PREFIX, ARCHIVE_PREFIX, ARCHIVE_INDEX_PREFIX,
        "history_boundary/v1/", RESTORE_EVIDENCE_PREFIX,
    ];
    let mut progress: Inventory = match db.db.get_pinned(INVENTORY_KEY)
        .map_err(|_| err("HISTORY_READ"))? {
        Some(raw) if raw.len() <= 512 => serde_json::from_slice(&raw)
            .map_err(|_| err("HISTORY_INVENTORY_INVALID"))?,
        Some(_) => return Err(err("HISTORY_INVENTORY_INVALID")),
        None => Inventory::default(),
    };
    let start = progress.bytes;
    let mut count = 0;
    let mut rows = db.db.raw_iterator();
    while let Some(&prefix) = PREFIXES.get(progress.prefix) {
        if progress.after.is_empty() {
            rows.seek(prefix);
        } else {
            rows.seek(&progress.after);
            if rows.key() == Some(progress.after.as_bytes()) {
                rows.next();
            }
        }
        while let Some((key, value)) = rows.item().filter(|(key, _)| key.starts_with(prefix.as_bytes())) {
            let key = std::str::from_utf8(key).ok().filter(|key| key.len() < 192)
                .ok_or_else(|| err("HISTORY_INVENTORY_INVALID"))?;
            let revision = key[prefix.len()..].split('/').nth(1)
                .and_then(|raw| raw.parse::<u64>().ok())
                .ok_or_else(|| err("HISTORY_INVENTORY_INVALID"))?;
            progress.revision = progress.revision.max(revision);
            progress.bytes = progress.bytes.checked_add(value.len() as u64)
                .ok_or_else(|| err("HISTORY_INVENTORY_INVALID"))?;
            if prefix == PAGE_PREFIX || prefix == ARCHIVE_PREFIX {
                progress.records += 1;
                progress.archived += u64::from(prefix == ARCHIVE_PREFIX);
            }
            count += 1;
            if count == 64 || progress.bytes - start >= 4 << 20 {
                progress.after = key.to_owned();
                batch.put(INVENTORY_KEY, serde_json::to_vec(&progress)
                    .map_err(|_| err("HISTORY_ENCODING"))?);
                return Ok(None);
            }
            rows.next();
        }
        rows.status().map_err(|_| err("HISTORY_READ"))?;
        progress.after.clear();
        progress.prefix += 1;
    }
    batch.delete(INVENTORY_KEY);
    Ok(Some(progress))
}

// Store::reopen changes scope_session and suspends the live owner. History
// writes use a single atomic RocksDB batch and cache no authoritative state.
// Flush the WAL, reread the batch outcome under the owner lock and invalidate
// in-flight attempts with a synchronous history-only commit instead.
pub(crate) fn reconcile_history(db: &mut Store) {
    let repair_pending = repair_reason(db).ok().flatten().is_some();
    if (!db.history_uncertain && !repair_pending) || db.is_uncertain()
        || db.history_retry_at.is_some_and(|at| at > std::time::Instant::now())
    {
        return;
    }
    let Some(registration) = db.history_registration.clone() else { return };
    let result = (|| -> Result<()> {
        db.db.flush_wal(true).map_err(|_| err("HISTORY_REOPEN_REQUIRED"))?;
        let mut state = worker_state(db, &registration)?;
        state.epoch = hash(&(&state.epoch, "history-reconcile", db.db.latest_sequence_number()))?;
        for job in state.jobs.values_mut() {
            job.release_running_claim();
        }
        let mut batch = WriteBatch::default();
        batch.put(KEY, encode(&state, &registration.limits)?);
        let mut copy = state.clone();
        checkpoint(&mut batch, &mut copy)?;
        write_history_batch(db, batch)
    })();
    if result.is_ok() {
        db.history_uncertain = false;
        db.history_retry_at = None;
        db.history_retries = 0;
    } else {
        let limits = &registration.limits;
        let delay = limits.retry_min_ms.saturating_mul(1 << db.history_retries)
            .min(limits.retry_max_ms).min(300_000);
        db.history_retry_at = Some(std::time::Instant::now() + std::time::Duration::from_millis(delay));
        db.history_retries = (db.history_retries + 1).min(16);
    }
}

fn worker_state(db: &mut Store, reg: &HistoryRegistration) -> Result<State> {
    let reason = repair_reason(db)?;
    if reason == Some("HISTORY_READ_RETRY_PENDING") {
        let state = read_queue(db)?.ok_or_else(|| err("HISTORY_WAITING_BASELINE"))?;
        let snapshot = db.persisted_snapshot()?.ok_or_else(|| err("HISTORY_WAITING_BASELINE"))?;
        let record = db.journal(snapshot.reference.journal_seq.saturating_sub(1), 1)?
            .pop().filter(|row| row.reference == snapshot.reference)
            .ok_or_else(|| err("HISTORY_ANCHOR_MISSING"))?;
        let mut batch = WriteBatch::default();
        batch.delete(REPAIR_KEY);
        stage_queue(db, &snapshot, &record.kind, &mut batch, Some(state), false, None)?;
        write_history_batch(db, batch)?;
        return read_queue(db)?.ok_or_else(|| err("HISTORY_WAITING_BASELINE"));
    }
    let mut previous = match read_queue(db) {
        Ok(Some(state)) if reason.is_none() => return Ok(state),
        Ok(None) if reason.is_none() => return Err(err("HISTORY_WAITING_BASELINE")),
        Ok(_) => None,
        Err(e) if e.0 == "HISTORY_RECONCILE_REQUIRED" => {
            if !matches!(reason, Some("HISTORY_CORRUPT_REBUILD_PENDING" | "HISTORY_ENCODING_REBUILD_PENDING")) {
                if db.previous().is_none() {
                    return Err(e);
                }
                let mut batch = WriteBatch::default();
                quarantine(db, &mut batch)?;
                write_history_batch(db, batch)?;
            }
            None
        }
        Err(e) => return Err(e),
    };
    let snapshot = db.persisted_snapshot()?.ok_or_else(|| {
        if reason.is_some() {
            err("HISTORY_RECONCILE_REQUIRED")
        } else {
            err("HISTORY_WAITING_BASELINE")
        }
    })?;
    let record = db.journal(snapshot.reference.journal_seq.saturating_sub(1), 1)?
        .pop().filter(|row| row.reference == snapshot.reference)
        .ok_or_else(|| err("HISTORY_ANCHOR_MISSING"))?;
    let mut batch = WriteBatch::default();
    let mut legacy = None;
    if previous.is_none() {
        previous = load_checkpoint(db, &reg.limits)?;
        if previous.is_none() {
            legacy = inventory(db, &mut batch)?;
            if legacy.is_none() {
                write_history_batch(db, batch)?;
                return Err(err("HISTORY_INVENTORY_PENDING"));
            }
        }
    }
    batch.delete(REPAIR_KEY);
    // A read-retry marker means the old value was never classified as
    // corrupt. Reapply the current online snapshot so revocation and other
    // ordinary owner changes become visible, while content/encoding markers
    // take the isolated rebuild path.
    let rebuilding = !matches!(reason, Some("HISTORY_READ_RETRY_PENDING"));
    stage_queue(db, &snapshot, &record.kind, &mut batch, previous, rebuilding, legacy)?;
    write_history_batch(db, batch)?;
    read(db)?.ok_or_else(|| err("HISTORY_WAITING_BASELINE"))
}

// A previous baseline can have a higher head. Admit the visible part now.
// Once the highest deferred slot finalizes, scan the ledger again. Both the
// continuous tail and the replayed declarations deduplicate against coverage.
fn defer_future(state: &mut State, gaps: &mut Vec<Gap>) {
    gaps.retain_mut(|gap| {
        if gap.from > gap.to || gap.to < state.head.slot {
            return true;
        }
        state.deferred_through = state.deferred_through.max(Some(gap.to));
        if gap.from >= state.head.slot {
            return false;
        }
        gap.to = state.head.slot - 1;
        true
    });
}

// During repair the retained ledger can extend beyond the archive pin in
// the latest snapshot. Re-sample its head every turn, including while the
// independent indexer is appending chunks. Never advance past rejected work.
fn replay_ledger(db: &Store, state: &mut State, reg: &HistoryRegistration, through: u64) -> Result<()> {
    let after = state.archive_replayed_through;
    const RECORDS_PER_TURN: usize = 16;
    let limit = if after == 0 { RECORDS_PER_TURN } else { 1 };
    let mut page = crate::store::read_page(db, &reg.chain_key, limit, 0, None)?;
    let tip = page.pin.as_ref().map_or(0, |pin| pin.ordinal);
    if tip < after || (tip < through && !page.pending) {
        return Err(err("HISTORY_GAP_LEDGER_PREFIX_PENDING"));
    }
    if after < tip {
        if after != 0 {
            page = crate::store::read_page(db, &reg.chain_key, RECORDS_PER_TURN, after, page.pin.as_ref())?;
        }
        let ordinal = page.records.last().ok_or_else(|| err("HISTORY_GAP_LEDGER_CORRUPT"))?.ordinal;
        let mut gaps: Vec<_> = page.records.into_iter().map(|row| row.gap).collect();
        defer_future(state, &mut gaps);
        let tail = state.tail_from;
        let result = add_ranges(state, &gaps, &reg.limits);
        // A sparse declaration is not a new contiguous finalized tail.
        state.tail_from = tail;
        result?;
        state.archive_replayed_through = ordinal;
    }
    state.archive_replay_pending = page.pending || state.archive_replayed_through < tip;
    state.rebuilding = state.archive_replay_pending || state.deferred_through.is_some();
    Ok(())
}

/// Called in the existing online owner WriteBatch. History failures are isolated
/// status; a fresh epoch still invalidates claims when the gap budget is full.
pub(crate) fn stage_snapshot(db: &Store, snapshot: &Snapshot, kind: &str, batch: &mut WriteBatch) {
    if db.history_registration.is_none() {
        return;
    }
    match repair_reason(db) {
        Ok(Some(_)) => return,
        Err(_) => {
            batch.put(REPAIR_KEY, RETRY_READ);
            return;
        }
        Ok(None) => {}
    }
    let previous = match read_queue(db) {
        Ok(state) => state,
        Err(e) if e.0 == "HISTORY_RECONCILE_REQUIRED" => {
            if quarantine(db, batch).is_err() {
                batch.put(REPAIR_KEY, RETRY_READ);
            }
            return;
        }
        Err(_) => {
            // Preserve the original value and retry reading it before deciding
            // whether it is corrupt. Even a revocation can arrive during I/O.
            batch.put(REPAIR_KEY, RETRY_READ);
            return;
        }
    };
    if stage_queue(db, snapshot, kind, batch, previous, false, None).is_err() {
        batch.put(REPAIR_KEY, REPAIR_ENCODING);
        batch.put(KEY, REPAIR_ENCODING);
    }
}

fn stage_queue(
    db: &Store,
    snapshot: &Snapshot,
    kind: &str,
    batch: &mut WriteBatch,
    previous: Option<State>,
    repair: bool,
    legacy: Option<Inventory>,
) -> Result<()> {
    let reg = db.history_registration.as_ref().ok_or_else(|| err("HISTORY_IDENTITY"))?;
    let dataset = HistoryDataset {
        chain_key: reg.chain_key.clone(),
        genesis_hash: reg.genesis_hash.clone(),
        scope_hash: hash(&(
            &snapshot.reference.scope_hash,
            snapshot
                .pools
                .iter()
                .map(|p| &p.pool_id)
                .collect::<Vec<_>>(),
        ))
        .unwrap_or_default(),
        decoder_hash: hash(&(
            "solana-history-transactions-json-v1",
            &snapshot.reference.adapter_set_hash,
            snapshot.reference.schema_version,
        ))
        .unwrap_or_default(),
        source_fingerprint: reg.source_fingerprint.clone(),
    };
    let head = HistoryHead {
        slot: snapshot.reference.block.number_or_slot,
        hash: snapshot.reference.block.hash.clone(),
        parent_hash: snapshot.reference.block.parent_hash.clone(),
        timestamp_ms: snapshot.reference.block.timestamp_ms,
    };
    let revoked = kind == "ONLINE_SCOPE_REVOKED";
    let same = previous.as_ref().is_some_and(|s| {
        s.dataset == dataset
            && s.owner_canonical_epoch == snapshot.reference.canonical_epoch
            && head.slot >= s.head.slot
            && (head.slot != s.head.slot || head.hash == s.head.hash)
    });
    let source: Option<serde_json::Value> = serde_json::from_str(&snapshot.source).ok();
    let online_source_epoch = hash(&(
        source.as_ref().and_then(|v| v.get("session_id")),
        source.as_ref().and_then(|v| v.get("wal_generation")),
    ))
    .unwrap_or_default();
    let baseline_replaced = previous.as_ref().is_some_and(|old| {
        snapshot
            .history_gaps
            .iter()
            .any(|g| g.reason.contains("HEAD_FIRST") && g.to >= old.head.slot && g.from < head.slot)
    });
    let canonical_revision = if same {
        previous.as_ref().unwrap().canonical_revision
    } else {
        match previous.as_ref() {
            Some(s) => s.canonical_revision.checked_add(1)
                .ok_or_else(|| err("HISTORY_REVISION_OVERFLOW"))?,
            None => snapshot.reference.canonical_epoch.max(
                legacy.as_ref().map_or(Ok(0), |rows| rows.revision.checked_add(1)
                    .ok_or_else(|| err("HISTORY_REVISION_OVERFLOW")))?,
            ),
        }
    };
    let epoch = if repair {
        hash(&("history-rebuild", db.scope_session, db.db.latest_sequence_number()))?
    } else if same
        && previous.as_ref().is_some_and(|s| {
            s.session == db.scope_session
                && s.revoked == revoked
                && s.online_source_epoch == online_source_epoch
        })
        && !baseline_replaced
    {
        previous.as_ref().unwrap().epoch.clone()
    } else {
        hash(&(
            &dataset,
            snapshot.reference.canonical_epoch,
            snapshot.reference.online_generation,
            snapshot.reference.journal_seq,
            db.scope_session,
            &online_source_epoch,
            revoked,
        ))
        .unwrap_or_default()
    };
    let epoch_changed = previous.as_ref().is_none_or(|s| s.epoch != epoch);
    let mut state = State {
        version: 1,
        dataset,
        canonical_revision,
        owner_canonical_epoch: snapshot.reference.canonical_epoch,
        online_source_epoch,
        epoch,
        session: db.scope_session,
        head,
        generation: snapshot.reference.online_generation,
        paused: previous.as_ref().is_some_and(|s| s.paused),
        revoked,
        enabled: reg.enabled,
        page_slots_hint: previous
            .as_ref()
            .filter(|_| same)
            .and_then(|s| s.page_slots_hint),
        last_rpc_source_fingerprint: previous
            .as_ref()
            .filter(|_| same)
            .and_then(|s| s.last_rpc_source_fingerprint.clone()),
        blocked_bytes_at: previous
            .as_ref()
            .filter(|_| same)
            .and_then(|s| s.blocked_bytes_at),
        jobs: if same {
            previous.as_ref().unwrap().jobs.clone()
        } else {
            BTreeMap::new()
        },
        covered: if same {
            previous.as_ref().unwrap().covered.clone()
        } else {
            Vec::new()
        },
        tail_from: previous
            .as_ref()
            .map_or(snapshot.reference.block.number_or_slot, |s| {
                s.tail_from.min(snapshot.reference.block.number_or_slot)
            }),
        gap_sync_pending: false,
        archive_replayed_through: previous
            .as_ref()
            .filter(|_| same && !repair)
            .map_or(0, |old| old.archive_replayed_through),
        archive_replay_pending: false,
        rebuilding: repair || previous.as_ref().is_some_and(|old| old.rebuilding),
        deferred_through: previous.as_ref().filter(|_| same).and_then(|old| old.deferred_through),
        records: previous.as_ref().map_or(0, |s| s.records),
        archived_records: previous.as_ref().map_or(0, |s| s.archived_records),
        bytes: previous.as_ref().map_or(0, |s| s.bytes),
        last_error: if same {
            previous.as_ref().unwrap().last_error.clone()
        } else {
            String::new()
        },
        source_status: previous
            .as_ref()
            .map_or_else(|| "UNKNOWN".into(), |s| s.source_status.clone()),
    };
    if let Some(rows) = legacy {
        state.bytes = rows.bytes;
        state.records = rows.records;
        state.archived_records = rows.archived;
    }
    if epoch_changed {
        for j in state.jobs.values_mut() {
            j.release_running_claim();
        }
    }
    if revoked && !same {
        if let Some(old) = &previous {
            // A revocation cannot schedule work against the new identity.
            // Retain the earliest affected slot so the next active anchor
            // can declare the range again under its own canonical revision.
            if let Some(from) = old
                .covered
                .iter()
                .map(|range| range.from)
                .chain(old.jobs.values().map(|job| job.from))
                .min()
            {
                state.tail_from = state.tail_from.min(from);
                state.gap_sync_pending = state.tail_from < state.head.slot;
            }
        }
    }
    if !revoked {
        let mut ranges = snapshot.history_gaps.clone();
        if let Some(old) = &previous {
            if state.head.slot > state.tail_from {
                ranges.push(Gap {
                    from: state.tail_from,
                    to: state.head.slot - 1,
                    reason: "FINALIZED_HISTORY_TAIL".into(),
                });
            }
            if !same {
                for range in old
                    .covered
                    .iter()
                    .map(|r| (r.from, r.to))
                    .chain(old.jobs.values().map(|j| (j.from, j.to)))
                {
                    if range.0 < state.head.slot {
                        ranges.push(Gap {
                            from: range.0,
                            to: range.1.min(state.head.slot - 1),
                            reason: "CANONICAL_OR_DATASET_REPAIR".into(),
                        });
                    }
                }
            }
        }
        if state.rebuilding {
            defer_future(&mut state, &mut ranges);
        }
        let tail = state.tail_from;
        if let Err(e) = add_ranges(&mut state, &ranges, &reg.limits) {
            if state.rebuilding {
                // A withheld declaration will be replayed from its original
                // source, not as an invented continuous interval to the head.
                state.tail_from = tail;
            }
            state.gap_sync_pending = true;
            state.last_error = e.0;
        }
    }
    if !revoked && !state.gap_sync_pending {
        state.tail_from = state.head.slot;
        if state.last_error == "HISTORY_QUEUE_BUDGET" {
            state.last_error.clear();
        }
    }
    let archive_before = state.archive_replayed_through;
    let archive_through = snapshot
        .history_gap_archive
        .as_ref()
        .map_or(0, |pin| pin.through);
    if !revoked {
        if state.rebuilding {
            state.archive_replay_pending = true;
            if state.deferred_through.is_some_and(|to| to < state.head.slot) {
                state.deferred_through = None;
                state.archive_replayed_through = 0;
            }
            if kind == "HISTORY_QUEUE_RESYNC" && !state.gap_sync_pending {
                match replay_ledger(db, &mut state, reg, archive_through) {
                    Ok(()) => state.last_error.clear(),
                    Err(error) => state.last_error = error.0,
                }
            }
        } else if let Some(archive) = &snapshot.history_gap_archive {
            if kind == "HISTORY_QUEUE_RESYNC"
                && !state.gap_sync_pending
                && archive_before < archive_through
            {
                let pin = crate::store::LedgerPin {
                    ordinal: archive_through,
                    sha256: archive.sha256.clone(),
                };
                let result =
                    crate::store::read_page(db, &reg.chain_key, 1, archive_before, Some(&pin))
                        .and_then(|mut page| {
                            page.records
                                .pop()
                                .ok_or_else(|| err("HISTORY_GAP_LEDGER_CORRUPT"))
                        })
                        .and_then(|record| {
                            add_ranges(&mut state, &[record.gap], &reg.limits)?;
                            Ok(record.ordinal)
                        });
                match result {
                    Ok(ordinal) => {
                        state.archive_replayed_through = ordinal;
                        if state.last_error == "HISTORY_GAP_LEDGER_PREFIX_PENDING" {
                            state.last_error.clear();
                        }
                    }
                    Err(error) => state.last_error = error.0,
                }
            }
        }
        state.archive_replay_pending |= state.archive_replayed_through < archive_through;
    }
    prune_completed(&mut state, &reg.limits);
    let bytes = match encode(&state, &reg.limits) {
        Ok(b) => b,
        Err(_) => {
            let rebuilding = repair || previous.as_ref().is_some_and(|old| old.rebuilding);
            let first = state.jobs.values().filter(|j| j.next.is_some()).min_by_key(|j| j.next);
            let seed = if rebuilding {
                state.tail_from = previous.as_ref().map_or(state.head.slot, |s| s.tail_from.min(state.head.slot));
                first.cloned()
            } else {
                if let Some(from) = first.and_then(|job| job.next) {
                    state.tail_from = state.tail_from.min(from);
                }
                None
            };
            state.gap_sync_pending = true;
            state.archive_replayed_through = archive_before;
            state.rebuilding = rebuilding;
            if rebuilding && state.deferred_through.is_none() {
                state.deferred_through = previous.as_ref().and_then(|old| old.deferred_through);
            }
            state.archive_replay_pending = !revoked && (state.rebuilding || archive_before < archive_through);
            state.last_error = "HISTORY_QUEUE_BUDGET".into();
            // Replaying a new declaration can exceed the byte limit even
            // when the old queue fit. Retain its progress and retry admission
            // later. Changed revisions must discard the old job identities.
            state.jobs = previous
                .as_ref()
                .filter(|_| same)
                .map_or_else(BTreeMap::new, |old| old.jobs.clone());
            if state.jobs.values().all(|job| job.next.is_none()) {
                if let Some(job) = seed {
                    // An oversized admission must still let at least one
                    // worker make progress against the unchanged cursor.
                    state.jobs.clear();
                    state.jobs.insert(job.id.clone(), job);
                }
            }
            if epoch_changed {
                for job in state.jobs.values_mut() {
                    job.release_running_claim();
                }
            }
            prune_completed(&mut state, &reg.limits);
            encode(&state, &reg.limits)?
        }
    };
    if kind == "HISTORY_QUEUE_RESYNC"
        && db.db.get_pinned(KEY).is_ok_and(|stored| {
            stored.is_some_and(|stored| stored.as_ref() == bytes.as_slice())
        })
    {
        return Ok(());
    }
    let pending_changed = previous
        .as_ref()
        .is_none_or(|old| pending_intervals(old) != pending_intervals(&state));
    if repair
        || !same
        || snapshot.history_gaps != db.previous_history_gaps()
        || pending_changed
    {
        checkpoint(batch, &mut state)?;
    }
    batch.put(KEY, bytes);
    Ok(())
}
#[derive(Clone)]
pub struct HistoryQueue {
    pub(crate) catalog_targets: Arc<BTreeMap<String, (usize, &'static str)>>,
    db: Arc<Mutex<Store>>,
    registration: HistoryRegistration,
}

pub(crate) struct HistoryBacklog {
    pub(crate) epoch: String,
    pub(crate) repair_active: bool,
    pub(crate) jobs: usize,
    pub(crate) job_limit: usize,
    pub(crate) retained_bytes: u64,
    pub(crate) byte_limit: u64,
    pub(crate) gap_count: usize,
    pub(crate) lag: u64,
    pub(crate) unqueued: u64,
    pub(crate) backlog_slots: u64,
    pub(crate) unqueued_slots: u64,
}
impl HistoryQueue {
    pub fn open(db: Arc<Mutex<Store>>, registration: HistoryRegistration) -> Result<Self> {
        registration.limits.validate()?;
        {
            let mut owner = db.lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
            owner.history_registration = Some(registration.clone());
        }
        Ok(Self { db, registration, catalog_targets: Arc::default() })
    }
    fn lock(&self) -> Result<MutexGuard<'_, Store>> {
        self.lock_store(false)
    }
    fn lock_store(&self, worker: bool) -> Result<MutexGuard<'_, Store>> {
        let mut db = self.db.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => err("HISTORY_OWNER_BUSY"),
            TryLockError::Poisoned(_) => err("STATE_LOCK_POISONED"),
        })?;
        if worker {
            if !db.history_uncertain && repair_reason(&db).ok().flatten().is_none()
                && matches!(read_queue(&db), Err(error) if error.0 == "HISTORY_RECONCILE_REQUIRED")
            {
                let mut batch = WriteBatch::default();
                if quarantine(&db, &mut batch).is_ok() {
                    let _ = write_history_batch(&mut db, batch);
                }
            }
            reconcile_history(&mut db);
            if repair_reason(&db).ok().flatten().is_some()
                && db.db.get(b"online/current").ok().flatten().is_none()
            {
                return Err(err("HISTORY_RECONCILE_REQUIRED"));
            }
        }
        if db.is_uncertain() || db.history_uncertain {
            return Err(err("HISTORY_REOPEN_REQUIRED"));
        }
        if db.history_registration.as_ref().is_none_or(|r| {
            r.chain_key != self.registration.chain_key
                || r.genesis_hash != self.registration.genesis_hash
                || r.source_fingerprint != self.registration.source_fingerprint
                || r.enabled != self.registration.enabled
                || r.limits != self.registration.limits
        }) {
            return Err(err("HISTORY_DATASET_CHANGED"));
        }
        Ok(db)
    }
    fn state(&self, db: &Store) -> Result<State> {
        let s = read(db)?.ok_or_else(|| err("HISTORY_WAITING_BASELINE"))?;
        if s.dataset.chain_key != self.registration.chain_key {
            return Err(err("HISTORY_IDENTITY"));
        }
        Ok(s)
    }

    fn lock_history_operation(&self, lease_until_ms: Option<u64>) -> Result<MutexGuard<'_, Store>> {
        // Give a concurrent owner read a chance to finish without fetching
        // the same page again or waiting through a long online transaction.
        let wait = self.registration.limits.poll_ms.min(50);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait);
        loop {
            match self.lock_store(lease_until_ms.is_none()) {
                Err(e)
                    if e.0 == "HISTORY_OWNER_BUSY"
                        && std::time::Instant::now() < deadline
                        && lease_until_ms
                            .is_none_or(|lease| xone_observability::now_ms() < lease) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                result => return result,
            }
        }
    }
    pub fn status(&self) -> Result<HistoryStatus> {
        let db = self.lock()?;
        let s = read(&db)?;
        let quota_blocked = s.as_ref().is_some_and(|state| {
            !state.revoked && state.quota_blocked(&self.registration.limits)
        });
        Ok(HistoryStatus {
            dataset: s.as_ref().map(|s| s.dataset.clone()),
            dataset_hash: s.as_ref().map(|s| hash(&s.dataset)).transpose()?,
            canonical_revision: s.as_ref().map_or(0, |s| s.canonical_revision),
            owner_canonical_epoch: s.as_ref().map_or(0, |s| s.owner_canonical_epoch),
            online_generation: s.as_ref().map_or(0, |s| s.generation),
            head: s.as_ref().map(|s| s.head.clone()),
            revoked: s.as_ref().is_some_and(|s| s.revoked),
            epoch: s.as_ref().map_or_else(String::new, |s| s.epoch.clone()),
            page_slots_hint: s.as_ref().and_then(|s| s.page_slots_hint),
            last_rpc_source_fingerprint: s
                .as_ref()
                .and_then(|s| s.last_rpc_source_fingerprint.clone()),
            jobs: s
                .as_ref()
                .map_or_else(Vec::new, |s| s.jobs.values().cloned().collect()),
            covered_ranges: s.as_ref().map_or_else(Vec::new, |s| s.covered.clone()),
            missing_ranges: s.as_ref().map_or_else(Vec::new, |s| {
                s.jobs
                    .values()
                    .filter_map(|j| {
                        j.next.map(|from| Gap {
                            from,
                            to: j.to,
                            reason: j.last_error.clone(),
                        })
                    })
                    .collect()
            }),
            coverage_policy: "DECLARED_GAPS_AND_FINALIZED_TAIL".into(),
            next_tail_to_enqueue: s.as_ref().map_or(0, |s| s.tail_from),
            gap_sync_pending: s
                .as_ref()
                .is_some_and(|s| s.rebuilding || s.gap_sync_pending || s.archive_replay_pending),
            backlog_slots: s.as_ref().filter(|state| !state.revoked && !state.rebuilding)
                .map(|state| self.backlog_for(state).backlog_slots),
            records: s.as_ref().map_or(0, |s| s.records),
            archived_records: s.as_ref().map_or(0, |s| s.archived_records),
            local_records: s.as_ref().map_or(0, State::local_records),
            bytes: s.as_ref().map_or(0, |s| s.bytes),
            last_error: if quota_blocked {
                "HISTORY_FACT_BUDGET".into()
            } else if s.as_ref().is_some_and(|s| s.deferred_through.is_some() && !s.archive_replay_pending) {
                "HISTORY_WAITING_FINALIZED_HEAD".into()
            } else if s.as_ref().is_some_and(|s| s.rebuilding && s.last_error.is_empty()) {
                "HISTORY_REBUILD_PENDING".into()
            } else {
                s.as_ref().map_or_else(String::new, |s| s.last_error.clone())
            },
            source_status: if quota_blocked {
                "QUOTA_PAUSED".into()
            } else if s.as_ref().is_some_and(|s| s.rebuilding) {
                "REBUILD_PENDING".into()
            } else {
                s.as_ref().map_or_else(|| "WAITING_BASELINE".into(), |s| s.source_status.clone())
            },
            enabled: self.registration.enabled,
            paused: s.as_ref().is_some_and(|s| s.paused),
            history_independent: true,
            historical_accounts_complete: false,
            limits: self.registration.limits.clone(),
        })
    }
    pub(crate) fn backlog(&self) -> Result<Option<HistoryBacklog>> {
        let db = self.lock()?;
        let Some(state) = read(&db)?.filter(|state| !state.revoked && !state.rebuilding) else {
            return Ok(None);
        };
        Ok(Some(self.backlog_for(&state)))
    }

    fn matches_registered_source(&self, dataset: &HistoryDataset) -> bool {
        dataset.genesis_hash == self.registration.genesis_hash
            && dataset.source_fingerprint == self.registration.source_fingerprint
    }

    fn backlog_for(&self, state: &State) -> HistoryBacklog {
        let pending: Vec<_> = state.jobs.values().filter_map(|job| job.next.map(|next| (next, job.to))).collect();
        let gap_count = pending.len();
        let mut oldest = state.head.slot;
        let mut backlog_slots = 0;
        for (from, to) in merge_slot_ranges(pending) {
            oldest = oldest.min(from);
            backlog_slots += to - from + 1;
        }
        let mut unqueued_slots = 0;
        if state.tail_from < state.head.slot {
            let existing = merge_slot_ranges(
                state.jobs.values().map(|job| (job.from, job.to))
                    .chain(state.covered.iter().map(|range| (range.from, range.to)))
                    .collect(),
            );
            let mut cursor = state.tail_from;
            let start = existing.partition_point(|&(_, end)| end < cursor);
            for &(from, to) in &existing[start..] {
                if cursor < from {
                    oldest = oldest.min(cursor);
                    unqueued_slots += from - cursor;
                }
                cursor = to + 1;
            }
            if cursor < state.head.slot {
                oldest = oldest.min(cursor);
                unqueued_slots += state.head.slot - cursor;
            }
        }
        HistoryBacklog {
            epoch: state.epoch.clone(),
            repair_active: self.registration.enabled
                && state.enabled
                && !state.paused
                && !state.revoked
                && self.matches_registered_source(&state.dataset)
                && !state.quota_blocked(&self.registration.limits),
            jobs: state.jobs.len(),
            job_limit: self.registration.limits.max_jobs,
            retained_bytes: state.bytes,
            byte_limit: self.registration.limits.max_history_bytes,
            gap_count,
            lag: state.head.slot.saturating_sub(oldest),
            unqueued: state.head.slot.saturating_sub(state.tail_from),
            backlog_slots: backlog_slots + unqueued_slots,
            unqueued_slots,
        }
    }

    pub fn pages(&self, limit: usize) -> Result<Vec<HistoryPage>> {
        if limit == 0 || limit > 16 {
            return Err(err("HISTORY_READ_BUDGET"));
        }
        let db = self.lock()?;
        let state = self.state(&db)?;
        if !self.matches_registered_source(&state.dataset) {
            return Err(err("HISTORY_DATASET_CHANGED"));
        }
        let prefix = format!(
            "{PAGE_PREFIX}{}/{:020}/",
            hash(&state.dataset)?,
            state.canonical_revision
        );
        let mut stored = Vec::new();
        let mut bytes = 0usize;
        for row in db
            .db
            .iterator(rocksdb::IteratorMode::From(
                prefix.as_bytes(),
                rocksdb::Direction::Forward,
            ))
            .take(limit)
        {
            let (key, value) = row.map_err(|_| err("HISTORY_READ"))?;
            if !key.starts_with(prefix.as_bytes()) {
                break;
            }
            bytes = bytes
                .checked_add(value.len())
                .ok_or_else(|| err("HISTORY_READ_BUDGET"))?;
            if bytes > self.registration.limits.max_batch_bytes {
                return Err(err("HISTORY_READ_BUDGET"));
            }
            stored.push((key, value));
        }
        drop(db);
        stored
            .iter()
            .map(|(key, bytes)| {
                let page = HistoryPage::decode(bytes)?;
                let expected_key = format!("{prefix}{:020}-{:020}", page.from, page.to);
                if key.as_ref() != expected_key.as_bytes()
                    || page.dataset != state.dataset
                    || page.canonical_revision != state.canonical_revision
                    || page.from > page.to
                    || page.to >= page.head.slot
                {
                    return Err(err("HISTORY_CORRUPT"));
                }
                Ok(page)
            })
            .collect()
    }

    pub fn archive_receipt(
        &self,
        dataset: &str,
        revision: u64,
        from: u64,
        to: u64,
    ) -> Result<HistoryArchiveReceipt> {
        if dataset.len() != 64
            || !dataset
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || from > to
        {
            return Err(err("HISTORY_ARCHIVE_IDENTITY"));
        }
        let db = self.lock()?;
        let key = format!("{ARCHIVE_PREFIX}{dataset}/{revision:020}/{from:020}-{to:020}");
        let row = db
            .db
            .get_pinned(key.as_bytes())
            .map_err(|_| err("HISTORY_READ"))?
            .ok_or_else(|| err("HISTORY_ARCHIVE_NOT_FOUND"))?;
        let receipt = HistoryArchiveReceipt::decode_stored(&row)?;
        let manifest = &receipt.manifest;
        if manifest.dataset.chain_key != self.registration.chain_key
            || hash(&manifest.dataset)? != dataset
            || (manifest.canonical_revision, manifest.from, manifest.to) != (revision, from, to)
        {
            return Err(err("HISTORY_CORRUPT"));
        }
        Ok(receipt)
    }

    pub(crate) fn restore_target(&self) -> Result<RestoreTarget> {
        let db = self.lock()?;
        let state = self.state(&db)?;
        if !state.paused || state.revoked {
            return Err(err("HISTORY_RESTORE_REQUIRES_PAUSED"));
        }
        if !self.matches_registered_source(&state.dataset) {
            return Err(err("HISTORY_DATASET_CHANGED"));
        }
        Ok(RestoreTarget {
            dataset: state.dataset,
            head: state.head,
            epoch: state.epoch,
            revision: state.canonical_revision,
            records: state.records,
        })
    }

    pub(crate) fn restore_evidence(
        &self,
        dataset: &str,
        revision: u64,
        from: u64,
        to: u64,
    ) -> Result<HistoryRestoreEvidence> {
        let receipt = self.archive_receipt(dataset, revision, from, to)?;
        let key = format!("{RESTORE_EVIDENCE_PREFIX}{dataset}/{revision:020}/{from:020}-{to:020}");
        let db = self.lock()?;
        let bytes = db
            .db
            .get_pinned(key.as_bytes())
            .map_err(|_| err("HISTORY_READ"))?
            .ok_or_else(|| err("HISTORY_RESTORE_EVIDENCE_NOT_FOUND"))?;
        HistoryRestoreEvidence::decode(&bytes, &receipt)
    }

    pub(crate) fn restore_archives(
        &self,
        target: &RestoreTarget,
        mut pages: Vec<RestorePage>,
        proofs: RestoreProofs,
        now: u64,
        expired: impl Fn() -> bool,
    ) -> Result<HistoryRestoreResult> {
        let mut db = self.lock()?;
        if expired() {
            return Err(err("HISTORY_RESTORE_DEADLINE"));
        }
        let mut state = self.state(&db)?;
        if !state.paused
            || state.revoked
            || state.epoch != target.epoch
            || state.dataset != target.dataset
            || state.canonical_revision != target.revision
            || state.head.slot < target.head.slot
            || (state.head.slot == target.head.slot && state.head != target.head)
        {
            return Err(err("HISTORY_RESTORE_STALE"));
        }
        let revision = pages
            .first()
            .ok_or_else(|| err("HISTORY_RESTORE_LIMIT"))?
            .receipt
            .manifest
            .canonical_revision;
        if !accepts_restore_revision(state.canonical_revision, state.records, revision) {
            return Err(err("HISTORY_RESTORE_REVISION"));
        }
        let dataset_revision = format!("{}/{revision:020}", hash(&state.dataset)?);
        let page_prefix = format!("{PAGE_PREFIX}{dataset_revision}/");
        let mut stored_edges = BTreeMap::new();
        let mut previous_to = None;
        for page in &mut pages {
            if expired() {
                return Err(err("HISTORY_RESTORE_DEADLINE"));
            }
            let manifest = &page.receipt.manifest;
            if manifest.dataset != state.dataset
                || manifest.canonical_revision != revision
                || manifest.from > manifest.to
                || manifest.to >= target.head.slot
                || previous_to.is_some_and(|to| to >= manifest.from)
            {
                return Err(err("HISTORY_ARCHIVE_IDENTITY"));
            }
            previous_to = Some(manifest.to);
            for (boundary, edge, previous_page) in [
                (manifest.from, &mut page.left, true),
                (manifest.to + 1, &mut page.right, false),
            ] {
                let key = format!("history_boundary/v1/{dataset_revision}/{boundary:020}");
                if let Some(row) = db
                    .db
                    .get_pinned(key.as_bytes())
                    .map_err(|_| err("HISTORY_READ"))?
                {
                    let stored = serde_json::from_slice(&row).map_err(|_| err("HISTORY_CORRUPT"))?;
                    if let Some(merged) = merge_boundary(edge, &stored)? {
                        *edge = merged;
                    }
                    stored_edges.insert(boundary, (stored, row.len()));
                } else if state.covered.iter().any(|r| {
                    if previous_page {
                        r.to + 1 == boundary
                    } else {
                        r.from == boundary
                    }
                }) {
                    let stored =
                        archived_neighbor_edge(&db, &page_prefix, boundary, previous_page, now)?;
                    if let Some(merged) = merge_boundary(edge, &stored)? {
                        *edge = merged;
                    }
                }
            }
        }
        // A page with omitted RPC heights can still be checked and completed
        // using the committed edges from earlier imports of the same revision.
        reconcile_restore_heights(&mut pages, &proofs.blocks)?;

        let mut batch = WriteBatch::default();
        let mut staged_edges = BTreeSet::new();
        let mut restored = 0;
        let mut restored_ranges = Vec::new();
        let mut added_bytes = 0u64;
        let mut replaced_bytes = 0u64;
        let limits = &self.registration.limits;

        for page in pages {
            if expired() {
                return Err(err("HISTORY_RESTORE_DEADLINE"));
            }
            let manifest = &page.receipt.manifest;
            let suffix = format!(
                "{dataset_revision}/{:020}-{:020}",
                manifest.from, manifest.to
            );
            let key = format!("{ARCHIVE_PREFIX}{suffix}");
            let bytes = page.receipt.encode_stored()?;
            let already_archived = if let Some(row) = db
                .db
                .get_pinned(key.as_bytes())
                .map_err(|_| err("HISTORY_READ"))?
            {
                let previous = HistoryArchiveReceipt::decode_stored(&row)?;
                if !previous.same_content(&page.receipt)
                    || !state
                        .covered
                        .iter()
                        .any(|r| r.from <= manifest.from && r.to >= manifest.to)
                {
                    return Err(err("HISTORY_ARCHIVE_CONFLICT"));
                }
                // The pinned contents may be restored from a new archive
                // endpoint. Refresh the location without counting a new page.
                if row.as_ref() != bytes.as_slice() {
                    replaced_bytes += row.len() as u64;
                    added_bytes += bytes.len() as u64;
                    batch.put(&key, &bytes);
                }
                true
            } else {
                false
            };
            if !already_archived
                && state.covered.iter().any(|r| r.from <= manifest.to && r.to >= manifest.from)
            {
                return Err(err("HISTORY_ARCHIVE_OVERLAP"));
            }
            let evidence_key = format!("{RESTORE_EVIDENCE_PREFIX}{suffix}");
            if let Some(row) = db.db.get_pinned(evidence_key.as_bytes()).map_err(|_| err("HISTORY_READ"))? {
                if !already_archived {
                    return Err(err("HISTORY_CORRUPT"));
                }
                // Keep the evidence of the first independently witnessed
                // restore. An idempotent import cannot rewrite provenance.
                HistoryRestoreEvidence::decode(&row, &page.receipt)?;
            } else {
                let mut slots = proofs.blocks.range(manifest.from..=manifest.to)
                    .map(|(&slot, _)| slot)
                    .collect::<BTreeSet<_>>();
                slots.insert(page.archived_head_slot);
                for edge in [&page.left, &page.right] {
                    let (slot, _) = edge.successor.as_ref()
                        .ok_or_else(|| err("HISTORY_COVERAGE_UNKNOWN"))?;
                    slots.insert(*slot);
                }
                slots.remove(&target.head.slot);
                let blocks = slots.into_iter().map(|slot| {
                    proofs.blocks.get(&slot).cloned()
                        .ok_or_else(|| err("HISTORY_COVERAGE_UNKNOWN"))
                }).collect::<Result<Vec<_>>>()?;
                let evidence = HistoryRestoreEvidence {
                    version: 2,
                    manifest_sha256: page.receipt.manifest_sha256.clone(),
                    page_sha256: manifest.page_sha256.clone(),
                    finalized_head: target.head.clone(),
                    checked_at_ms: proofs.checked_at_ms,
                    sources: proofs.sources.clone(),
                    blocks,
                };
                evidence.validate(&page.receipt)?;
                let bytes = serde_json::to_vec(&evidence).map_err(|_| err("HISTORY_ENCODING"))?;
                if bytes.len() > HistoryRestoreEvidence::MAX_BYTES {
                    return Err(err("HISTORY_RESTORE_EVIDENCE_IDENTITY"));
                }
                added_bytes += bytes.len() as u64;
                batch.put(evidence_key, bytes);
            }
            for (boundary, edge) in [(manifest.from, page.left), (manifest.to + 1, page.right)] {
                if !staged_edges.insert(boundary) {
                    continue;
                }
                let edge = match stored_edges.get(&boundary) {
                    Some((stored, bytes)) => match merge_boundary(stored, &edge)? {
                        Some(merged) => {
                            replaced_bytes += *bytes as u64;
                            merged
                        }
                        None => continue,
                    },
                    None => edge,
                };
                let encoded = serde_json::to_vec(&edge).map_err(|_| err("HISTORY_ENCODING"))?;
                added_bytes += encoded.len() as u64;
                let edge_key = format!("history_boundary/v1/{dataset_revision}/{boundary:020}");
                batch.put(edge_key, encoded);
            }
            if !already_archived {
                added_bytes += bytes.len() as u64;
                batch.put(key, bytes);
                merge_covered(&mut state.covered, manifest.from, manifest.to);
                restored_ranges.push((manifest.from, manifest.to));
                restored += 1;
            }
        }
        if !batch.is_empty() {
            // Reclaimed receipt bytes can fund another page in the same batch
            // regardless of its position in the scan. Account for the bytes
            // before validating the state with the updated record count.
            let retained_bytes = state
                .bytes
                .checked_sub(replaced_bytes)
                .and_then(|bytes| bytes.checked_add(added_bytes))
                .filter(|bytes| *bytes <= limits.max_history_bytes)
                .ok_or_else(|| err("HISTORY_FACT_BUDGET"))?;
            state.update_archive_bytes(retained_bytes, limits);
        }
        if restored != 0 {
            let same_revision = state.canonical_revision == revision;
            state.canonical_revision = revision;
            state.records = state
                .records
                .checked_add(restored as u64)
                .ok_or_else(|| err("HISTORY_FACT_BUDGET"))?;
            state.archived_records = state
                .archived_records
                .checked_add(restored as u64)
                .ok_or_else(|| err("HISTORY_FACT_BUDGET"))?;
            let mut pending = Vec::new();
            state.jobs.retain(|_, job| {
                let Some(from) = job.next else {
                    return false;
                };
                if !same_revision
                    || restored_ranges
                        .iter()
                        .any(|&(start, end)| start <= job.to && end >= from)
                {
                    pending.push(Gap {
                        from,
                        to: job.to,
                        reason: "ARCHIVE_RESTORE".into(),
                    });
                    return false;
                }
                // The restore advances the lease epoch. Unaffected jobs keep
                // their range, retry state and source hints.
                if job.phase == HistoryPhase::Running {
                    job.phase = HistoryPhase::Pending;
                    job.lease_until_ms = 0;
                    job.claim_head = None;
                }
                true
            });
            // A fresh owner has no prior tail cursor. Rebuild gaps from the
            // recovered coverage through the current finalized head.
            pending.push(Gap {
                from: state.covered[0].from,
                to: state.head.slot - 1,
                reason: "ARCHIVE_RESTORE".into(),
            });
            let first_pending = pending
                .iter()
                .map(|gap| gap.from)
                .min()
                .unwrap_or(state.head.slot);
            let prior_tail = state.tail_from;
            let retained_jobs = state.jobs.clone();
            match add_ranges(&mut state, &pending, limits) {
                Ok(()) => {}
                Err(error) if error.0 == "HISTORY_QUEUE_BUDGET" => {
                    state.tail_from = state.tail_from.min(prior_tail);
                    state.gap_sync_pending = true;
                    state.last_error = error.0;
                }
                Err(error) => return Err(error),
            }
            state.epoch = hash(&(
                &state.epoch,
                "solana-history-archive-restore/1",
                state.records,
            ))?;
            match encode(&state, limits) {
                Ok(_) => {}
                Err(error) if error.0 == "HISTORY_QUEUE_BUDGET" => {
                    state.jobs = retained_jobs;
                    state.tail_from = prior_tail.min(first_pending);
                    state.gap_sync_pending = true;
                    state.last_error = error.0;
                }
                Err(error) => return Err(error),
            }
        }
        if !batch.is_empty() {
            batch.put(KEY, encode(&state, limits)?);
            checkpoint(&mut batch, &mut state)?;
            if expired() {
                return Err(err("HISTORY_RESTORE_DEADLINE"));
            }
            write(&mut db, batch)?;
        }
        Ok(HistoryRestoreResult {
            restored,
            canonical_revision: state.canonical_revision,
            covered_ranges: state.covered,
        })
    }

    pub(crate) fn archive_candidates(
        &self,
        maximum: u8,
    ) -> Result<Option<HistoryArchiveSelection>> {
        let mut db = self.lock()?;
        let Some(state) = read(&db)? else {
            return Ok(None);
        };
        if state.paused || state.local_records() == 0 || maximum == 0 {
            return Ok(None);
        }
        let limits = &self.registration.limits;
        let room_for_next_page = state.local_records() < limits.max_records
            && state
                .bytes
                .checked_add(limits.max_batch_bytes as u64 + PAGE_COMMIT_RESERVE_BYTES)
                .is_some_and(|bytes| bytes <= limits.max_history_bytes);
        let rotate = u64::from(maximum) < state.local_records();
        let cursor = if rotate {
            db.db
                .get_pinned(ARCHIVE_SCAN_KEY)
                .map_err(|_| err("HISTORY_READ"))?
                .as_deref()
                .filter(|row| row.len() <= MAX_ARCHIVE_SCAN_BYTES)
                .and_then(|row| serde_json::from_slice::<ArchiveScanCursor>(row).ok())
                .filter(|cursor| {
                    cursor.after.len() == PAGE_KEY_BYTES
                        && cursor.after.starts_with(PAGE_PREFIX)
                        && (1..=limits.max_records).contains(&cursor.remaining)
                })
        } else {
            None
        };
        let remaining = cursor
            .as_ref()
            .map_or(state.local_records(), |cursor| cursor.remaining);
        let count = state.local_records().min(u64::from(maximum)).min(remaining);
        let mut iter = db.db.raw_iterator();
        if let Some(cursor) = &cursor {
            iter.seek(cursor.after.as_bytes());
            if iter.key() == Some(cursor.after.as_bytes()) {
                iter.next();
            }
        } else {
            iter.seek(PAGE_PREFIX.as_bytes());
        }
        let mut pages = Vec::with_capacity(count as usize);
        let mut first = None;
        let mut last = Vec::new();
        for _ in 0..count {
            iter.status().map_err(|_| err("HISTORY_READ"))?;
            if !iter.key().is_some_and(|key| key.starts_with(PAGE_PREFIX.as_bytes())) {
                iter.seek(PAGE_PREFIX.as_bytes());
                iter.status().map_err(|_| err("HISTORY_READ"))?;
            }
            let (key, raw) = iter.item().ok_or_else(|| err("HISTORY_CORRUPT"))?;
            let suffix = key
                .strip_prefix(PAGE_PREFIX.as_bytes())
                .and_then(|key| std::str::from_utf8(key).ok())
                .ok_or_else(|| err("HISTORY_CORRUPT"))?;
            if first.as_deref() == Some(key) {
                return Err(err("HISTORY_CORRUPT"));
            }
            first.get_or_insert_with(|| key.to_vec());
            last.clear();
            last.extend_from_slice(key);
            if raw.is_empty() || raw.len() > MAX_HISTORY_BATCH_BYTES {
                pages.push(Err(err("HISTORY_CORRUPT")));
                iter.next();
                continue;
            }
            let index = db.db
                .get_pinned(format!("{ARCHIVE_INDEX_PREFIX}{suffix}").as_bytes())
                .map_err(|_| err("HISTORY_READ"))?;
            if index.as_ref().is_some_and(|value| value.len() > MAX_ARCHIVE_INDEX_BYTES) {
                pages.push(Err(err("HISTORY_CORRUPT")));
            } else {
                pages.push(Ok(HistoryArchiveCandidate {
                    suffix: suffix.to_owned(),
                    payload: bytes::Bytes::copy_from_slice(raw),
                    index: index.as_deref().map(<[u8]>::to_vec),
                    committed: None,
                }));
            }
            iter.next();
        }
        drop(iter);
        // Limit a sweep to its starting backlog so arrivals cannot delay the
        // next pass over a retained failed page. The cursor never frees data.
        if rotate {
            let cursor = ArchiveScanCursor {
                after: String::from_utf8(last).map_err(|_| err("HISTORY_CORRUPT"))?,
                remaining: remaining - count,
            };
            let bytes = serde_json::to_vec(&cursor).map_err(|_| err("HISTORY_ENCODING"))?;
            let mut batch = WriteBatch::default();
            batch.put(ARCHIVE_SCAN_KEY, bytes);
            write(&mut db, batch)?;
        }
        Ok(Some(HistoryArchiveSelection {
            pages,
            room_for_next_page,
        }))
    }

    pub(crate) fn prepare_archive(
        &self,
        candidate: HistoryArchiveCandidate,
        now: u64,
    ) -> Result<HistoryArchivePage> {
        let HistoryArchiveCandidate {
            suffix,
            payload,
            index,
            committed,
        } = candidate;
        let HistoryArchiveIndex { manifest, edges } = match &index {
            Some(index) => serde_json::from_slice(index).map_err(|_| err("HISTORY_CORRUPT"))?,
            None => {
                let page: HistoryPage =
                    serde_json::from_slice(&payload).map_err(|_| err("HISTORY_CORRUPT"))?;
                if page.from > page.to || page.to >= page.head.slot {
                    return Err(err("HISTORY_CORRUPT"));
                }
                let edges = [
                    history_runtime::archived_edge(&page, true, now)?,
                    history_runtime::archived_edge(&page, false, now)?,
                ];
                HistoryArchiveIndex {
                    manifest: HistoryArchiveManifest {
                        version: 1,
                        dataset: page.dataset,
                        canonical_revision: page.canonical_revision,
                        from: page.from,
                        to: page.to,
                        page_sha256: hex::encode(Sha256::digest(&payload)),
                        page_bytes: payload.len(),
                    },
                    edges,
                }
            }
        };
        if manifest.version != 1
            || manifest.dataset.chain_key != self.registration.chain_key
            || manifest.from > manifest.to
            || manifest.to == u64::MAX
            || manifest.page_bytes != payload.len()
            || !is_sha256(&manifest.page_sha256)
            || suffix != format!(
                "{}/{:020}/{:020}-{:020}",
                hash(&manifest.dataset)?, manifest.canonical_revision, manifest.from, manifest.to
            )
            || (index.is_some() && committed.is_none()
                && manifest.page_sha256 != hex::encode(Sha256::digest(&payload)))
        {
            return Err(err("HISTORY_CORRUPT"));
        }
        Ok(HistoryArchivePage {
            suffix,
            payload,
            manifest,
            edges,
            index,
        })
    }

    pub(crate) fn finish_archive(
        &self,
        page: &HistoryArchivePage,
        receipt: &HistoryArchiveReceipt,
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool> {
        if cancelled() {
            return Ok(false);
        }
        if receipt.manifest != page.manifest {
            return Err(err("HISTORY_ARCHIVE_IDENTITY"));
        }
        let bytes = receipt.encode_stored()?;
        let key = format!("{PAGE_PREFIX}{}", page.suffix);
        let receipt_key = format!("{ARCHIVE_PREFIX}{}", page.suffix);
        let index_key = format!("{ARCHIVE_INDEX_PREFIX}{}", page.suffix);
        let mut db = self.lock()?;
        let mut state = self.state(&db)?;
        {
            let local = db
                .db
                .get_pinned(key.as_bytes())
                .map_err(|_| err("HISTORY_READ"))?;
            let archived = db
                .db
                .get_pinned(receipt_key.as_bytes())
                .map_err(|_| err("HISTORY_READ"))?;
            if let Some(archived) = archived {
                let existing = HistoryArchiveReceipt::decode_stored(&archived)?;
                if local.is_none() && existing.same_content(receipt) {
                    return Ok(false);
                }
                return Err(err("HISTORY_CORRUPT"));
            }
            if state.paused
                || state.local_records() == 0
                || local.as_deref() != Some(page.payload.as_ref())
            {
                return Err(err("HISTORY_ARCHIVE_STALE"));
            }
            let index = db.db.get_pinned(index_key.as_bytes())
                .map_err(|_| err("HISTORY_READ"))?;
            if index.as_deref() != page.index.as_deref() {
                return Err(err("HISTORY_ARCHIVE_STALE"));
            }
        }

        let mut batch = WriteBatch::default();
        let mut added_bytes = bytes.len() as u64;
        let revision = page
            .suffix
            .rsplit_once('/')
            .ok_or_else(|| err("HISTORY_CORRUPT"))?
            .0;
        for (boundary, edge) in [page.manifest.from, page.manifest.to + 1]
            .into_iter()
            .zip(&page.edges)
        {
            let edge_key = format!("history_boundary/v1/{revision}/{boundary:020}");
            if let Some(row) = db
                .db
                .get_pinned(edge_key.as_bytes())
                .map_err(|_| err("HISTORY_READ"))?
            {
                let stored: history_runtime::HistoryEdge =
                    serde_json::from_slice(&row).map_err(|_| err("HISTORY_CORRUPT"))?;
                if let Some(merged) = merge_boundary(&stored, edge)? {
                    let encoded = serde_json::to_vec(&merged).map_err(|_| err("HISTORY_ENCODING"))?;
                    added_bytes += encoded.len().saturating_sub(row.len()) as u64;
                    batch.put(edge_key, encoded);
                }
            } else {
                let encoded = serde_json::to_vec(edge).map_err(|_| err("HISTORY_ENCODING"))?;
                added_bytes += encoded.len() as u64;
                batch.put(edge_key, encoded);
            }
        }
        let retained_bytes = state
            .bytes
            .checked_sub(page.payload.len() as u64)
            .and_then(|n| n.checked_sub(page.index.as_ref().map_or(0, Vec::len) as u64))
            .and_then(|n| n.checked_add(added_bytes))
            .filter(|n| *n <= self.registration.limits.max_history_bytes)
            .ok_or_else(|| err("HISTORY_FACT_BUDGET"))?;
        state.archived_records += 1;
        state.update_archive_bytes(retained_bytes, &self.registration.limits);
        batch.delete(key);
        batch.delete(index_key);
        batch.put(receipt_key, bytes);
        batch.put(KEY, encode(&state, &self.registration.limits)?);
        checkpoint(&mut batch, &mut state)?;
        if cancelled() {
            return Ok(false);
        }
        write(&mut db, batch)?;
        Ok(true)
    }

    pub fn set_paused(&self, paused: bool) -> Result<()> {
        self.set_paused_and_notify(paused, || {})
    }

    pub(crate) fn set_paused_and_notify(&self, paused: bool, notify: impl FnOnce()) -> Result<()> {
        let mut db = self.lock()?;
        let mut s = self.state(&db)?;
        s.paused = paused;
        for j in s.jobs.values_mut() {
            j.release_running_claim();
        }
        let mut batch = WriteBatch::default();
        batch.put(KEY, encode(&s, &self.registration.limits)?);
        checkpoint(&mut batch, &mut s)?;
        write(&mut db, batch)?;
        // Publish the control change before releasing the owner lock.
        notify();
        Ok(())
    }
    pub fn claim(&self, now: u64) -> Result<Option<HistoryClaim>> {
        Ok(self.claim_pages(now, 1)?.pop())
    }

    pub(crate) fn claim_pages(&self, now: u64, maximum: u8) -> Result<Vec<HistoryClaim>> {
        if maximum == 0 {
            return Ok(Vec::new());
        }
        let mut db = self.lock_history_operation(None)?;
        let mut s = worker_state(&mut db, &self.registration)?;
        if s.dataset.chain_key != self.registration.chain_key {
            return Err(err("HISTORY_IDENTITY"));
        }
        if !self.registration.enabled || !s.enabled || s.paused || s.revoked {
            return Ok(Vec::new());
        }
        if !self.matches_registered_source(&s.dataset) {
            return Err(err("HISTORY_DATASET_CHANGED"));
        }
        let limits = &self.registration.limits;
        if s.quota_blocked(limits) {
            if s.last_error != "HISTORY_FACT_BUDGET" || s.source_status != "QUOTA_PAUSED" {
                s.last_error = "HISTORY_FACT_BUDGET".into();
                s.source_status = "QUOTA_PAUSED".into();
                save(&mut db, &s, limits)?;
            }
            return Ok(Vec::new());
        }
        if s.gap_sync_pending || s.archive_replay_pending || s.tail_from < s.head.slot {
            if let Some(snapshot) = db.persisted_snapshot()? {
                let mut batch = WriteBatch::default();
                stage_snapshot(&db, &snapshot, "HISTORY_QUEUE_RESYNC", &mut batch);
                if !batch.is_empty() {
                    write(&mut db, batch)?;
                    s = self.state(&db)?;
                }
            }
        }
        let session_changed = s.session != db.scope_session;
        if session_changed {
            s.epoch = hash(&(&s.epoch, db.scope_session))?;
            s.session = db.scope_session;
            for j in s.jobs.values_mut() {
                j.release_running_claim();
            }
        }
        let mut resume = s.blocked_bytes_at.take().is_some();
        if s.last_error == "HISTORY_FACT_BUDGET" {
            s.last_error.clear();
            resume = true;
        }
        if s.source_status == "QUOTA_PAUSED" {
            s.source_status = "UNKNOWN".into();
            resume = true;
        }
        // Archival frees quota at the queue level. A sibling commit may
        // already have cleared its global error while this job is in backoff.
        for job in s.jobs.values_mut().filter(|job| {
            job.last_error == "HISTORY_FACT_BUDGET"
                && (job.phase != HistoryPhase::Running || job.lease_until_ms <= now)
        }) {
            job.release_running_claim();
            job.phase = HistoryPhase::Pending;
            job.due_ms = 0;
            job.last_error.clear();
            job.consecutive_failures = 0;
            resume = true;
        }
        // Give the earliest gap one retry without fresh sibling reads. A
        // second failure returns to ordinary scheduling and backoff. Apply
        // the same ordering if the scheduler could reserve only one permit.
        let deadline_retry = s.oldest_deadline_retry(now);
        let next = match deadline_retry {
            Some(job) if job.due_ms <= now => Some(job.id.clone()),
            Some(_) => None,
            None => s.next_claim_id(now),
        };
        let Some(id) = next else {
            if resume || session_changed {
                if resume {
                    save(&mut db, &s, limits)?;
                } else {
                    save_claim_metadata(&mut db, &s, limits)?;
                }
            }
            return Ok(Vec::new());
        };
        let page_reserve = limits.max_batch_bytes as u64 + PAGE_COMMIT_RESERVE_BYTES;
        let running = s
            .jobs
            .values()
            .filter(|job| job.phase == HistoryPhase::Running && job.lease_until_ms > now)
            .count() as u64;
        let record_slots = limits.max_records.saturating_sub(s.local_records());
        let byte_slots = limits.max_history_bytes.saturating_sub(s.bytes) / page_reserve;
        let concurrency = if deadline_retry.is_some() {
            u64::from(running == 0)
        } else {
            // A lone page may shrink to fit the remaining byte budget.
            // Concurrent reads must account for the existing full reservations.
            u64::from(maximum)
                .min(record_slots)
                .min(byte_slots.max(1))
                .saturating_sub(running)
        } as usize;
        if concurrency == 0 {
            if resume || session_changed {
                if resume {
                    save(&mut db, &s, limits)?;
                } else {
                    save_claim_metadata(&mut db, &s, limits)?;
                }
            }
            return Ok(Vec::new());
        }
        let mut claims = Vec::with_capacity(concurrency);
        claims.push(s.issue_claim(id, now, limits)?);
        let mut encoded = encode(&s, limits)?;
        let mut checkpoint_needed = false;
        while claims.len() < concurrency {
            let mut batch = s.clone();
            let mut next_id = batch.next_claim_id(now);
            if next_id.is_none() {
                for claim in &claims {
                    next_id = batch.split_claim_tail(claim, limits)?;
                    checkpoint_needed |= next_id.is_some();
                    if next_id.is_some() {
                        break;
                    }
                }
            }
            let Some(next_id) = next_id else {
                break;
            };
            let claim = batch.issue_claim(next_id, now, limits)?;
            match encode(&batch, limits) {
                Ok(bytes) => encoded = bytes,
                Err(error) if error.0 == "HISTORY_QUEUE_BUDGET" => break,
                Err(error) => return Err(error),
            }
            s = batch;
            claims.push(claim);
        }
        let mut batch = WriteBatch::default();
        batch.put(KEY, encoded);
        if checkpoint_needed {
            checkpoint(&mut batch, &mut s)?;
        }
        let revision = format!("{}/{:020}", hash(&s.dataset)?, s.canonical_revision);
        for claim in &mut claims {
            for (boundary, hint) in [
                (claim.from, &mut claim.first_block_hint),
                (claim.to + 1, &mut claim.last_block_hint),
            ] {
                let key = format!("history_boundary/v1/{revision}/{boundary:020}");
                if let Some(raw) = db
                    .db
                    .get_pinned(key.as_bytes())
                    .map_err(|_| err("HISTORY_READ"))?
                {
                    *hint = Some(serde_json::from_slice(&raw).map_err(|_| err("HISTORY_CORRUPT"))?);
                }
            }
        }
        write(&mut db, batch)?;
        claims.sort_unstable_by_key(|claim| claim.from);
        Ok(claims)
    }
    fn valid<'a>(
        &self,
        db: &Store,
        s: &'a mut State,
        c: &HistoryClaim,
        now: u64,
    ) -> Result<&'a mut HistoryJob> {
        if s.epoch != c.epoch
            || s.session != c.session
            || c.session != db.scope_session
            || s.dataset != c.dataset
            || !self.matches_registered_source(&s.dataset)
            || s.canonical_revision != c.canonical_revision
            || !self.registration.enabled
            || !s.enabled
            || s.revoked
            || s.paused
        {
            return Err(err("HISTORY_STALE_CLAIM"));
        }
        let j = s
            .jobs
            .get_mut(&c.id)
            .ok_or_else(|| err("HISTORY_STALE_CLAIM"))?;
        if j.phase != HistoryPhase::Running
            || j.attempt != c.attempt
            || j.lease_until_ms != c.lease_until_ms
            || now.max(xone_observability::now_ms()) >= j.lease_until_ms
            || j.next != Some(c.from)
            || c.to != j.claim_end(c.from, self.registration.limits.page_slots)
            || j.claim_head.as_ref() != Some(&c.head)
        {
            return Err(err("HISTORY_STALE_CLAIM"));
        }
        Ok(j)
    }
    pub fn renew(&self, c: &HistoryClaim, now: u64) -> Result<HistoryClaim> {
        let mut db = self.lock()?;
        let mut state = self.state(&db)?;
        let job = self.valid(&db, &mut state, c, now)?;
        job.lease_until_ms = now
            .max(xone_observability::now_ms())
            .checked_add(self.registration.limits.lease_ms)
            .ok_or_else(|| err("HISTORY_LEASE"))?;
        let mut renewed = c.clone();
        renewed.lease_until_ms = job.lease_until_ms;
        save_claim_state(&mut db, &state, &self.registration.limits, c, false)?;
        Ok(renewed)
    }
    pub fn retry(&self, c: &HistoryClaim, now: u64, reason: &str) -> Result<()> {
        let mut db = self.lock()?;
        let mut s = self.state(&db)?;
        let j = self.valid(&db, &mut s, c, now)?;
        j.start_backoff(reason);
        let width = c.to - c.from + 1;
        let reduced = if width > 1
            && matches!(
                reason,
                "HISTORY_RESPONSE_BUDGET"
                    | "HISTORY_PAGE_BUDGET"
                    | "HISTORY_SOURCE_DEADLINE"
                    | "HISTORY_HTTP_RATE_LIMIT"
                    | "HISTORY_REMAINING_BYTES"
            ) {
            let reduced = width / 2;
            j.page_slots = Some(reduced);
            Some(reduced)
        } else {
            None
        };
        let limits = &self.registration.limits;
        // The HTTP source already tracks the full Retry-After cooldown.
        // Keep the queue's minimum interval for a zero or expired header.
        let delay = if reason == "HISTORY_HTTP_RETRY_AFTER" {
            limits.retry_min_ms
        } else {
            limits
                .retry_min_ms
                .saturating_mul(1u64 << j.consecutive_failures)
                .min(limits.retry_max_ms)
        };
        j.due_ms = now.saturating_add(delay);
        s.last_error = j.last_error.clone();
        if let Some(reduced) = reduced.filter(|_| reason != "HISTORY_REMAINING_BYTES") {
            s.page_slots_hint = Some(
                s.page_slots_hint
                    .map_or(reduced, |width| width.min(reduced)),
            );
        }
        s.source_status = if reason == "HISTORY_FACT_BUDGET" {
            if s.local_records() < self.registration.limits.max_records {
                s.blocked_bytes_at = Some(self.registration.limits.max_history_bytes);
            }
            "QUOTA_PAUSED"
        } else {
            "UNKNOWN_OR_UNAVAILABLE"
        }
        .into();
        if reason == "HISTORY_FACT_BUDGET" {
            save_claim_state(&mut db, &s, &self.registration.limits, c, true)
        } else {
            save_claim_state(&mut db, &s, &self.registration.limits, c, false)
        }
    }

    pub(crate) fn defer_retention(
        &self,
        c: &HistoryClaim,
        first_available: u64,
        source: Option<&str>,
        now: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        let mut db = self.lock_history_operation(Some(c.lease_until_ms))?;
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        let mut state = self.state(&db)?;
        let job = self.valid(&db, &mut state, c, now)?;
        if first_available <= c.from
            || first_available >= c.head.slot
            || source.is_some_and(|value| !is_sha256(value))
        {
            return Err(err("HISTORY_RETENTION_UNKNOWN"));
        }
        let limits = &self.registration.limits;
        job.start_backoff("HISTORY_SOURCE_RETENTION");
        job.preferred_rpc_source_fingerprint = None;
        job.deferred_rpc_source_fingerprint = source.map(str::to_owned);
        job.due_ms = now.saturating_add(limits.retry_max_ms);
        let last = job.to;
        let head = job.bound_head.clone();
        state.last_error = job.last_error.clone();
        state.source_status = "UNKNOWN_OR_UNAVAILABLE".into();

        let metadata = if first_available <= last {
            let id = hash(&(
                &state.dataset,
                state.canonical_revision,
                first_available,
                last,
            ))?;
            let mut suffix = HistoryJob::pending(id.clone(), first_available, last, head);
            suffix.preferred_rpc_source_fingerprint = source.map(str::to_owned);
            if state.jobs.insert(id.clone(), suffix).is_some() {
                return Err(err("HISTORY_RECONCILE_REQUIRED"));
            }
            state.jobs.get_mut(&c.id).unwrap().to = first_available - 1;
            // The retained prefix and the readable suffix commit together.
            // A full queue retains the original job for a later retry.
            prune_completed(&mut state, limits);
            let mut encoded = encode(&state, limits);
            if encoded.as_ref().is_err_and(|e| e.0 == "HISTORY_QUEUE_BUDGET") && source.is_some() {
                state
                    .jobs
                    .get_mut(&id)
                    .unwrap()
                    .preferred_rpc_source_fingerprint = None;
                encoded = encode(&state, limits);
            }
            match encoded {
                Ok(metadata) => metadata,
                Err(error) if error.0 == "HISTORY_QUEUE_BUDGET" => {
                    state.jobs.remove(&id);
                    state.jobs.get_mut(&c.id).unwrap().to = last;
                    encode(&state, limits)?
                }
                Err(error) => return Err(error),
            }
        } else {
            encode(&state, limits)?
        };
        let mut batch = WriteBatch::default();
        batch.put(KEY, metadata);
        checkpoint(&mut batch, &mut state)?;
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        if xone_observability::now_ms() >= c.lease_until_ms {
            return Err(err("HISTORY_STALE_CLAIM"));
        }
        write(&mut db, batch)
    }

    pub fn cancel(&self, c: &HistoryClaim, now: u64) -> Result<()> {
        let mut db = self.lock()?;
        let mut s = self.state(&db)?;
        let j = self.valid(&db, &mut s, c, now)?;
        j.release_running_claim();
        save_claim_state(&mut db, &s, &self.registration.limits, c, false)
    }
    pub fn complete(&self, c: &HistoryClaim, page: HistoryPage, now: u64) -> Result<()> {
        let prepared = self.prepare_page(c, page, now, HistoryPageOrigin::Caller)?;
        self.commit_prepared_page(prepared, now).map(|_| ())
    }
    pub(crate) fn prepare_page(
        &self,
        c: &HistoryClaim,
        page: HistoryPage,
        now: u64,
        origin: HistoryPageOrigin,
    ) -> Result<PreparedHistoryPage> {
        self.prepare_page_with_cancel(c, page, now, origin, &|| false)
    }

    pub(crate) fn prepare_page_with_cancel(
        &self,
        c: &HistoryClaim,
        mut page: HistoryPage,
        now: u64,
        origin: HistoryPageOrigin,
        cancelled: &impl Fn() -> bool,
    ) -> Result<PreparedHistoryPage> {
        let mut catalog_requests = BTreeSet::new();
        let (left, right, transferred) = history_runtime::validate_page(
            c,
            &page,
            &self.registration.limits,
            now,
            matches!(origin, HistoryPageOrigin::Caller),
            cancelled,
            |_, _, transactions| {
                if !self.catalog_targets.is_empty() {
                    for transaction in transactions {
                        if cancelled() {
                            return Err(err("HISTORY_CANCELLED"));
                        }
                        history_catalog::observe(&self.catalog_targets, transaction, &mut catalog_requests);
                    }
                }
                Ok(())
            },
        )?;
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        for block in &mut page.produced {
            block.transactions = serde_json::Value::Null;
        }
        let limits = &self.registration.limits;
        let bytes = page.encode_for_commit(limits.max_batch_bytes, cancelled)?;
        let page_sha256 = hex::encode(Sha256::digest(&bytes));
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        let can_widen = matches!(
            origin,
            HistoryPageOrigin::Rpc {
                source_has_headroom: true,
                ..
            }
        ) && page.to == c.to
            && c.to - c.from + 1 < limits.page_slots
            && page.can_add_observed_slot(transferred, bytes.len(), limits.max_batch_bytes)?;
        Ok(PreparedHistoryPage {
            catalog_requests,
            claim: c.clone(),
            to: page.to,
            produced: page.produced.len(),
            rpc_source_fingerprint: page.rpc_source_fingerprint,
            bytes: bytes.into(),
            page_sha256,
            left,
            right,
            can_widen,
            defer_rpc_source: matches!(origin, HistoryPageOrigin::Rpc { deferred_slot: Some(slot), .. }
                if page.to < c.to && slot == page.to + 1),
        })
    }

    pub(crate) fn commit_prepared_page(
        &self,
        page: PreparedHistoryPage,
        now: u64,
    ) -> Result<HistoryArchiveCandidate> {
        self.commit_prepared_page_with_cancel(page, now, &|| false)
    }

    pub(crate) fn commit_prepared_page_with_cancel(
        &self,
        page: PreparedHistoryPage,
        now: u64,
        cancelled: &impl Fn() -> bool,
    ) -> Result<HistoryArchiveCandidate> {
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        let PreparedHistoryPage {
            catalog_requests,
            claim,
            to,
            produced,
            rpc_source_fingerprint,
            bytes,
            page_sha256,
            mut left,
            mut right,
            can_widen,
            defer_rpc_source,
        } = page;
        let c = &claim;
        // Preparation is independent of the current owner. Recheck the
        // original lease and both adjacent edges before extending coverage.
        let mut db = self.lock_history_operation(Some(c.lease_until_ms))?;
        let mut s = self.state(&db)?;
        self.valid(&db, &mut s, c, now)?;
        if bytes.len() > self.registration.limits.max_batch_bytes {
            return Err(err("HISTORY_PAGE_BUDGET"));
        }
        let dataset_revision = format!("{}/{:020}", hash(&c.dataset)?, c.canonical_revision);
        let page_prefix = format!("{PAGE_PREFIX}{dataset_revision}/");
        let suffix = format!("{dataset_revision}/{:020}-{to:020}", c.from);
        let key = format!("{PAGE_PREFIX}{suffix}");
        let index_key = format!("{ARCHIVE_INDEX_PREFIX}{suffix}");
        if db
            .db
            .get_pinned(key.as_bytes())
            .map_err(|_| err("HISTORY_READ"))?
            .is_some()
            || db
                .db
                .get_pinned(format!("{ARCHIVE_PREFIX}{suffix}").as_bytes())
                .map_err(|_| err("HISTORY_READ"))?
                .is_some()
            || db.db
                .get_pinned(index_key.as_bytes())
                .map_err(|_| err("HISTORY_READ"))?
                .is_some()
        {
            return Err(err("HISTORY_DUPLICATE"));
        }
        let mut batch = WriteBatch::default();
        let mut stored_bytes = bytes.len() as u64;
        let load_boundary = |boundary: u64, previous_page| -> Result<_> {
            let key = format!("history_boundary/v1/{dataset_revision}/{boundary:020}");
            let stored = if let Some(row) = db
                .db
                .get_pinned(key.as_bytes())
                .map_err(|_| err("HISTORY_READ"))?
            {
                let edge = serde_json::from_slice(&row).map_err(|_| err("HISTORY_CORRUPT"))?;
                Some((edge, row.len()))
            } else if s.covered.iter().any(|range| {
                if previous_page {
                    range.to.checked_add(1) == Some(boundary)
                } else {
                    range.from == boundary
                }
            }) {
                let edge = archived_neighbor_edge(&db, &page_prefix, boundary, previous_page, now)?;
                Some((edge, 0))
            } else {
                None
            };
            Ok((key, stored))
        };
        let (left_key, prior) = load_boundary(c.from, true)?;
        let (right_key, next) = load_boundary(to + 1, false)?;
        // Reconcile both edges before writing the boundary rows and archive
        // index. Legacy local pages can supply the same height evidence.
        for (stored, edge) in [(&prior, &mut left), (&next, &mut right)] {
            if let Some((stored, _)) = stored {
                if let Some(merged) = merge_boundary(edge, stored)? {
                    *edge = merged;
                }
            }
        }
        if left.successor_height.is_some() {
            history_runtime::extend_boundary_height(&left.clone(), &mut left, &mut right, produced)?;
        } else if right.successor_height.is_some() {
            history_runtime::backfill_boundary_height(
                &right.clone(), &mut left, &mut right, produced,
            )?;
        }
        for (key, edge, stored) in [(left_key, &left, prior), (right_key, &right, next)] {
            let mut previous_bytes = 0;
            if let Some((previous, len)) = stored {
                if len != 0 && previous == *edge {
                    continue;
                }
                previous_bytes = len;
            }
            let encoded = serde_json::to_vec(edge).map_err(|_| err("HISTORY_ENCODING"))?;
            stored_bytes += encoded.len().saturating_sub(previous_bytes) as u64;
            batch.put(key, encoded);
        }
        let index = serde_json::to_vec(&HistoryArchiveIndex {
            manifest: HistoryArchiveManifest {
                version: 1,
                dataset: c.dataset.clone(),
                canonical_revision: c.canonical_revision,
                from: c.from,
                to,
                page_sha256,
                page_bytes: bytes.len(),
            },
            edges: [left, right],
        })
        .map_err(|_| err("HISTORY_ENCODING"))?;
        if index.len() > MAX_ARCHIVE_INDEX_BYTES {
            return Err(err("HISTORY_PAGE_BUDGET"));
        }
        stored_bytes += index.len() as u64;
        if s.local_records() >= self.registration.limits.max_records {
            return Err(err("HISTORY_FACT_BUDGET"));
        }
        if s.bytes
            .checked_add(stored_bytes)
            .is_none_or(|n| n > self.registration.limits.max_history_bytes)
        {
            return Err(err(if c.from < c.to {
                "HISTORY_REMAINING_BYTES"
            } else {
                "HISTORY_FACT_BUDGET"
            }));
        }
        let j = s.jobs.get_mut(&c.id).unwrap();
        let limit = self.registration.limits.page_slots;
        let width = j.page_slots.unwrap_or(limit).min(limit);
        if to < c.to {
            let completed = to - c.from + 1;
            j.page_slots = Some(completed);
            s.page_slots_hint = Some(
                s.page_slots_hint
                    .map_or(completed, |hint| hint.min(completed)),
            );
        } else if can_widen && c.to - c.from + 1 == width && width < limit {
            j.page_slots = Some(width + 1);
            if s.page_slots_hint == Some(width) {
                s.page_slots_hint = Some(width + 1);
            }
        }
        j.next = if to >= j.to { None } else { Some(to + 1) };
        j.preferred_rpc_source_fingerprint = None;
        j.deferred_rpc_source_fingerprint = if defer_rpc_source && j.next.is_some() {
            rpc_source_fingerprint.clone()
        } else {
            None
        };
        j.phase = if j.next.is_none() {
            HistoryPhase::Complete
        } else {
            HistoryPhase::Pending
        };
        j.lease_until_ms = 0;
        j.claim_head = None;
        j.due_ms = 0;
        j.last_error.clear();
        j.consecutive_failures = 0;
        merge_covered(&mut s.covered, c.from, to);
        s.records += 1;
        s.bytes += stored_bytes;
        s.last_rpc_source_fingerprint = rpc_source_fingerprint;
        s.last_error.clear();
        s.source_status = "PUBLIC_FINALIZED_TRANSACTIONS_ONLY".into();
        prune_completed(&mut s, &self.registration.limits);
        let limits = &self.registration.limits;
        let mut metadata = encode(&s, limits);
        if metadata
            .as_ref()
            .is_err_and(|e| e.0 == "HISTORY_QUEUE_BUDGET")
            && defer_rpc_source
            && s.jobs
                .get_mut(&c.id)
                .and_then(|job| job.deferred_rpc_source_fingerprint.take())
                .is_some()
        {
            // A source preference is optional when the verified cursor and
            // boundaries already consume the available queue metadata budget.
            metadata = encode(&s, limits);
        }
        batch.put(key, &bytes);
        batch.put(index_key, &index);
        batch.put(KEY, metadata?);
        checkpoint(&mut batch, &mut s)?;
        self.stage_catalog_requests(&db, &mut batch, catalog_requests)?;
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        if xone_observability::now_ms() >= c.lease_until_ms {
            return Err(err("HISTORY_STALE_CLAIM"));
        }
        write(&mut db, batch)?;
        Ok(HistoryArchiveCandidate {
            suffix,
            payload: bytes,
            index: Some(index),
            committed: Some(to - c.from + 1),
        })
    }
}

#[cfg(test)]
#[path = "history_queue_recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
#[path = "history_recovery_model_tests.rs"]
mod recovery_model_tests;

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn a_legacy_boundary_can_be_strengthened_without_replacing_a_known_successor() {
        let old = history_runtime::HistoryEdge {
            predecessor: (1, "parent".into()),
            successor: None,
            successor_height: None,
        };
        let mut proven = old.clone();
        proven.successor = Some((2, "successor".into()));
        assert!(merge_boundary(&old, &proven).unwrap().is_some());
        assert!(merge_boundary(&proven, &old).unwrap().is_none());
        assert!(merge_boundary(&proven, &proven).unwrap().is_none());
        let mut with_height = proven.clone();
        with_height.successor_height = Some(1);
        assert!(merge_boundary(&proven, &with_height).unwrap().is_some());
        assert!(merge_boundary(&with_height, &proven).unwrap().is_none());
        let mut wrong_height = with_height.clone();
        wrong_height.successor_height = Some(2);
        assert_eq!(
            merge_boundary(&with_height, &wrong_height).unwrap_err().0,
            "HISTORY_ADJACENT_PAGE_CONFLICT"
        );
        let mut conflict = proven.clone();
        conflict.successor = Some((2, "different".into()));
        assert_eq!(
            merge_boundary(&proven, &conflict).unwrap_err().0,
            "HISTORY_ADJACENT_PAGE_CONFLICT"
        );
    }

    fn state() -> State {
        let head = HistoryHead {
            slot: 10,
            hash: "head".into(),
            parent_hash: "parent".into(),
            timestamp_ms: 1,
        };
        let dataset = HistoryDataset {
            chain_key: "solana:test".into(),
            genesis_hash: "genesis".into(),
            scope_hash: "scope".into(),
            decoder_hash: "decoder".into(),
            source_fingerprint: "source".into(),
        };
        let id = String::from("job");
        let mut jobs = BTreeMap::new();
        jobs.insert(
            id.clone(),
            HistoryJob {
                id,
                from: 1,
                to: 2,
                next: Some(1),
                page_slots: None,
                phase: HistoryPhase::Pending,
                attempt: 0,
                consecutive_failures: 0,
                lease_until_ms: 0,
                due_ms: 0,
                last_error: String::new(),
                claim_head: None,
                bound_head: head.clone(),
                preferred_rpc_source_fingerprint: None,
                deferred_rpc_source_fingerprint: None,
            },
        );
        State {
            version: 1,
            dataset,
            canonical_revision: 1,
            owner_canonical_epoch: 1,
            online_source_epoch: "online".into(),
            epoch: "epoch".into(),
            session: 1,
            head,
            generation: 1,
            paused: false,
            revoked: false,
            enabled: true,
            page_slots_hint: None,
            last_rpc_source_fingerprint: None,
            blocked_bytes_at: None,
            jobs,
            covered: vec![],
            tail_from: 1,
            gap_sync_pending: false,
            archive_replayed_through: 0,
            archive_replay_pending: false,
            rebuilding: false,
            deferred_through: None,
            records: 0,
            archived_records: 0,
            bytes: 0,
            last_error: String::new(),
            source_status: "READY".into(),
        }
    }

    #[test]
    fn archive_scan_resumes_after_an_unusable_page_and_wraps_after_reopen() {
        let path = std::env::temp_dir().join(format!(
            "xone-history-archive-scan-{}",
            std::process::id()
        ));
        let open = || Arc::new(Mutex::new(Store::open(&path, "chain-parser-rust", 1).unwrap()));
        let limits = HistoryLimits::default();
        let registration =
            HistoryRegistration::new("solana:test", "genesis", "rpc", true, limits.clone())
                .unwrap();
        let db = open();
        let queue = HistoryQueue::open(db.clone(), registration.clone()).unwrap();
        let mut initial = state();
        initial.dataset.source_fingerprint = registration.source_fingerprint.clone();
        initial.records = 3;
        initial.bytes = 2;
        let dataset = hash(&initial.dataset).unwrap();
        let page_key = |slot| format!("{PAGE_PREFIX}{dataset}/{:020}/{slot:020}-{slot:020}", 1);
        {
            let mut db = db.lock().unwrap();
            initial.session = db.scope_session;
            let mut batch = WriteBatch::default();
            batch.put(KEY, encode(&initial, &limits).unwrap());
            batch.put(page_key(1), b"");
            batch.put(page_key(2), b"a");
            batch.put(page_key(3), b"b");
            write(&mut db, batch).unwrap();
        }
        let first = queue.archive_candidates(1).unwrap().unwrap();
        assert_eq!(first.pages[0].as_ref().unwrap_err().0, "HISTORY_CORRUPT");
        drop(queue);
        drop(db);

        let db = open();
        let queue = HistoryQueue::open(db.clone(), registration).unwrap();
        let second = queue.archive_candidates(1).unwrap().unwrap();
        let third = queue.archive_candidates(1).unwrap().unwrap();
        assert_eq!(second.pages[0].as_ref().unwrap().payload.as_ref(), b"a");
        assert_eq!(third.pages[0].as_ref().unwrap().payload.as_ref(), b"b");
        {
            let mut db = db.lock().unwrap();
            let mut current = read(&db).unwrap().unwrap();
            current.records += 1;
            current.bytes += 1;
            let mut batch = WriteBatch::default();
            batch.put(KEY, encode(&current, &limits).unwrap());
            batch.put(page_key(4), b"c");
            write(&mut db, batch).unwrap();
        }
        let wrapped = queue.archive_candidates(2).unwrap().unwrap();
        assert!(wrapped.pages[0].is_err());
        assert_eq!(wrapped.pages[1].as_ref().unwrap().payload.as_ref(), b"a");
        {
            let db = db.lock().unwrap();
            let retained = read(&db).unwrap().unwrap();
            assert_eq!(retained.local_records(), 4);
            assert_eq!(retained.archived_records, 0);
            assert_eq!(db.db.get(page_key(1)).unwrap().unwrap(), b"");
        }
        drop(queue);
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn archive_restore_checks_committed_heights_across_later_imports() {
        for right_height in [23, 24] {
            let path = std::env::temp_dir().join(format!(
                "xone-restore-committed-heights-{}-{right_height}",
                std::process::id()
            ));
            let db = Arc::new(Mutex::new(
                Store::open(&path, "chain-parser-rust", 1).unwrap(),
            ));
            let limits = HistoryLimits::default();
            let registration =
                HistoryRegistration::new("solana:test", "genesis", "rpc", true, limits.clone())
                    .unwrap();
            let mut initial = state();
            initial.paused = true;
            initial.dataset.source_fingerprint = registration.source_fingerprint.clone();
            let queue = HistoryQueue::open(db.clone(), registration).unwrap();
            {
                let mut db = db.lock().unwrap();
                initial.session = db.scope_session;
                save(&mut db, &initial, &limits).unwrap();
            }
            let dataset_hash = hash(&initial.dataset).unwrap();
            let digest = "a".repeat(64);
            let parent_slot = |slot: u64| if slot == 5 { 3 } else { slot - 1 };
            let edge = |slot, height| history_runtime::HistoryEdge {
                predecessor: (parent_slot(slot), format!("block-{}", parent_slot(slot))),
                successor: Some((slot, format!("block-{slot}"))),
                successor_height: height,
            };
            let page = |from, to, next, left_height, right_height| RestorePage {
                receipt: HistoryArchiveReceipt {
                    manifest: HistoryArchiveManifest {
                        version: 1,
                        dataset: initial.dataset.clone(),
                        canonical_revision: 1,
                        from,
                        to,
                        page_sha256: digest.clone(),
                        page_bytes: 1,
                    },
                    page_url: String::new(),
                    manifest_url: String::new(),
                    manifest_sha256: digest.clone(),
                },
                archived_head_slot: 10,
                left: edge(from, left_height),
                right: edge(next, right_height),
            };
            let proofs = |slots: &[u64]| RestoreProofs {
                checked_at_ms: 1,
                sources: BTreeMap::from([(
                    digest.clone(),
                    RestoreHeadWitness {
                        opening_response_sha256: digest.clone(),
                        closing_response_sha256: digest.clone(),
                    },
                )]),
                blocks: slots
                    .iter()
                    .map(|&slot| {
                        (
                            slot,
                            RestoreBlockWitness {
                                slot,
                                block_hash: format!("block-{slot}"),
                                parent_slot: parent_slot(slot),
                                parent_hash: format!("block-{}", parent_slot(slot)),
                                block_height: None,
                                ordered_primary_signatures_sha256: Some(digest.clone()),
                                transaction_projection_sha256: Some(digest.clone()),
                                source_fingerprint: digest.clone(),
                                response_sha256: digest.clone(),
                            },
                        )
                    })
                    .collect(),
            };
            let now = xone_observability::now_ms();
            let first = queue
                .restore_archives(
                    &queue.restore_target().unwrap(),
                    vec![
                        page(1, 2, 3, Some(18), Some(20)),
                        page(7, 8, 9, Some(right_height), Some(right_height + 2)),
                    ],
                    proofs(&[1, 2, 3, 7, 8, 9]),
                    now,
                    || false,
                )
                .unwrap();
            assert_eq!(first.restored, 2);

            let bridge = queue.restore_archives(
                &queue.restore_target().unwrap(),
                vec![page(3, 4, 5, None, None), page(5, 6, 7, None, None)],
                proofs(&[3, 5, 6, 7]),
                now,
                || false,
            );
            if right_height == 23 {
                let result = bridge.unwrap();
                assert_eq!(result.restored, 2);
                assert_eq!(result.covered_ranges.len(), 1);
                assert_eq!(
                    (result.covered_ranges[0].from, result.covered_ranges[0].to),
                    (1, 8)
                );
                let key = format!("history_boundary/v1/{dataset_hash}/{:020}/{:020}", 1, 5);
                let row = db.lock().unwrap().db.get(&key).unwrap().unwrap();
                let boundary: history_runtime::HistoryEdge = serde_json::from_slice(&row).unwrap();
                assert_eq!(boundary.successor_height, Some(21));
            } else {
                assert!(matches!(bridge, Err(error) if error.0 == "HISTORY_BLOCK_HEIGHT_CONFLICT"));
                assert_eq!(queue.restore_target().unwrap().records, 2);
                assert_eq!(
                    queue.archive_receipt(&dataset_hash, 1, 3, 4).unwrap_err().0,
                    "HISTORY_ARCHIVE_NOT_FOUND"
                );
            }
            drop(queue);
            drop(db);
            std::fs::remove_dir_all(path).unwrap();
        }
    }

    #[test]
    fn a_second_deadline_releases_the_oldest_gap_reservation() {
        let path =
            std::env::temp_dir().join(format!("xone-oldest-deadline-{}", std::process::id()));
        let db = Arc::new(Mutex::new(
            Store::open(&path, "chain-parser-rust", 1).unwrap(),
        ));
        let limits = HistoryLimits::default();
        let registration =
            HistoryRegistration::new("solana:test", "genesis", "rpc", true, limits.clone())
                .unwrap();
        let mut initial = state();
        initial.dataset.source_fingerprint = registration.source_fingerprint.clone();
        initial.tail_from = initial.head.slot;
        let later = HistoryJob::pending("later".into(), 5, 8, initial.head.clone());
        initial.jobs.insert(later.id.clone(), later);
        let queue = HistoryQueue::open(db.clone(), registration).unwrap();
        {
            let mut db = db.lock().unwrap();
            initial.session = db.scope_session;
            save(&mut db, &initial, &limits).unwrap();
        }
        let now = xone_observability::now_ms();
        let first = queue.claim(now).unwrap().unwrap();
        assert_eq!((first.from, first.to), (1, 2));
        queue.retry(&first, now, "HISTORY_SOURCE_DEADLINE").unwrap();

        let due = now + 2 * limits.retry_min_ms;
        assert!(queue.claim(due - 1).unwrap().is_none());
        assert!(queue.claim_pages(due - 1, 4).unwrap().is_empty());
        let retry = queue.claim_pages(due, 4).unwrap();
        assert_eq!(retry.len(), 1);
        assert_eq!((retry[0].from, retry[0].to), (1, 1));
        queue.cancel(&retry[0], due).unwrap();
        let retry = queue.claim_pages(due, 4).unwrap();
        assert_eq!(retry.len(), 1);
        assert_eq!((retry[0].from, retry[0].to), (1, 1));
        queue
            .retry(&retry[0], due, "HISTORY_SOURCE_DEADLINE")
            .unwrap();
        let other = queue.claim_pages(due, 4).unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!((other[0].from, other[0].to), (5, 5));
        drop(queue);
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn legacy_neighbor_height_is_written_to_both_boundaries_and_archive_index() {
        use serde_json::json;
        let path = std::env::temp_dir().join(format!("xone-legacy-height-{}", std::process::id()));
        let db = Arc::new(Mutex::new(
            Store::open(&path, "chain-parser-rust", 1).unwrap(),
        ));
        let limits = HistoryLimits::default();
        let registration =
            HistoryRegistration::new("solana:test", "genesis", "rpc", true, limits.clone())
                .unwrap();
        let mut initial = state();
        initial.dataset.source_fingerprint = registration.source_fingerprint.clone();
        initial.head.hash = bs58::encode([1; 32]).into_string();
        initial.head.parent_hash = bs58::encode([2; 32]).into_string();
        let job = initial.jobs.get_mut("job").unwrap();
        job.from = 3;
        job.to = 4;
        job.next = Some(3);
        job.bound_head = initial.head.clone();
        initial.tail_from = initial.head.slot;
        let head = &initial.head;
        let receipt = |method: &str, params, result| RpcReceipt {
            method: method.into(),
            params,
            response: serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result})).unwrap(),
        };
        let page = |from, to, height: Option<u64>| {
            let mut raw = vec![
                receipt("getGenesisHash", json!([]), json!(initial.dataset.genesis_hash)),
                receipt("getSlot", json!([{"commitment":"finalized"}]), json!(head.slot)),
                receipt(
                    "getBlock",
                    json!([head.slot,{"commitment":"finalized","encoding":"json","transactionDetails":"none"}]),
                    json!({
                        "blockhash":head.hash,"previousBlockhash":head.parent_hash,"parentSlot":0,
                        "blockHeight":height,
                    }),
                ),
                receipt("getBlocks", json!([from,to,{"commitment":"finalized"}]), json!([])),
            ];
            raw.extend_from_within(..3);
            HistoryPage {
                dataset: initial.dataset.clone(),
                canonical_revision: initial.canonical_revision,
                history_epoch: initial.epoch.clone(),
                verification: "PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2".into(),
                historical_accounts_complete: false,
                skipped: history_runtime::skipped_ranges(from, to, &[]),
                genesis_hash: initial.dataset.genesis_hash.clone(),
                source_fingerprint: initial.dataset.source_fingerprint.clone(),
                rpc_source_fingerprint: None,
                from,
                to,
                head: head.clone(),
                produced: vec![],
                raw,
            }
        };
        let prior = page(1, 2, Some(8));
        let current = page(3, 4, None);
        let revision = format!(
            "{}/{:020}", hash(&initial.dataset).unwrap(), initial.canonical_revision,
        );
        let prior_bytes = serde_json::to_vec(&prior).unwrap();
        initial.records = 1;
        initial.bytes = prior_bytes.len() as u64;
        merge_covered(&mut initial.covered, prior.from, prior.to);
        let queue = HistoryQueue::open(db.clone(), registration).unwrap();
        {
            let mut db = db.lock().unwrap();
            let key = format!("{PAGE_PREFIX}{revision}/{:020}-{:020}", prior.from, prior.to);
            db.db.put(key, prior_bytes).unwrap();
            initial.session = db.scope_session;
            save(&mut db, &initial, &limits).unwrap();
        }

        let now = xone_observability::now_ms();
        let claim = queue.claim(now).unwrap().unwrap();
        let prepared = queue.prepare_page(&claim, current, now, HistoryPageOrigin::Caller).unwrap();
        assert_eq!(prepared.left.successor_height, None);
        assert_eq!(prepared.right.successor_height, None);
        let committed = queue.commit_prepared_page(prepared, now).unwrap();
        let index: HistoryArchiveIndex = serde_json::from_slice(&committed.index.unwrap()).unwrap();
        for (boundary, archived) in [3, 5].into_iter().zip(index.edges) {
            let key = format!("history_boundary/v1/{revision}/{boundary:020}");
            let raw = db.lock().unwrap().db.get(key).unwrap().unwrap();
            let persisted: history_runtime::HistoryEdge = serde_json::from_slice(&raw).unwrap();
            assert_eq!(persisted, archived);
            assert_eq!(persisted.successor_height, Some(8));
        }
        drop(queue);
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn prepared_page_cannot_advance_a_reissued_claim() {
        use serde_json::{json, Value};
        let path = std::env::temp_dir().join(format!("xone-prepared-page-{}", std::process::id()));
        let db = Arc::new(Mutex::new(
            Store::open(&path, "chain-parser-rust", 1).unwrap(),
        ));
        let limits = HistoryLimits::default();
        let registration =
            HistoryRegistration::new("solana:test", "genesis", "rpc", true, limits.clone())
                .unwrap();
        let mut initial = state();
        initial.dataset.source_fingerprint = registration.source_fingerprint.clone();
        initial.head.hash = bs58::encode([1; 32]).into_string();
        initial.head.parent_hash = bs58::encode([2; 32]).into_string();
        initial.jobs.get_mut("job").unwrap().bound_head = initial.head.clone();
        initial.tail_from = initial.head.slot;
        let queue = HistoryQueue::open(db.clone(), registration).unwrap();
        {
            let mut db = db.lock().unwrap();
            initial.session = db.scope_session;
            save(&mut db, &initial, &limits).unwrap();
        }
        let now = xone_observability::now_ms();
        let claim = queue.claim(now).unwrap().unwrap();
        let receipt = |method: &str, params: Value, result: Value| RpcReceipt {
            method: method.into(),
            params,
            response: serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result})).unwrap(),
        };
        let head = &claim.head;
        let mut raw = vec![
            receipt("getGenesisHash", json!([]), json!("genesis")),
            receipt(
                "getSlot",
                json!([{"commitment":"finalized"}]),
                json!(head.slot),
            ),
            receipt(
                "getBlock",
                json!([head.slot,{"commitment":"finalized","encoding":"json","transactionDetails":"none"}]),
                json!({"blockhash":head.hash,"previousBlockhash":head.parent_hash,"parentSlot":0}),
            ),
        ];
        raw.push(receipt(
            "getBlocks",
            json!([claim.from,claim.to,{"commitment":"finalized"}]),
            json!([]),
        ));
        raw.extend_from_within(..3);
        let page = HistoryPage {
            dataset: claim.dataset.clone(),
            canonical_revision: claim.canonical_revision,
            history_epoch: claim.epoch.clone(),
            verification: "PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2".into(),
            historical_accounts_complete: false,
            skipped: history_runtime::skipped_ranges(claim.from, claim.to, &[]),
            genesis_hash: claim.dataset.genesis_hash.clone(),
            source_fingerprint: claim.dataset.source_fingerprint.clone(),
            rpc_source_fingerprint: None,
            from: claim.from,
            to: claim.to,
            head: claim.head.clone(),
            produced: vec![],
            raw,
        };
        let encoded = serde_json::to_vec(&page).unwrap();
        assert_eq!(
            page.encode_for_commit(encoded.len(), &|| false).unwrap(),
            encoded
        );
        assert_eq!(
            page.encode_for_commit(encoded.len() - 1, &|| false)
                .unwrap_err()
                .0,
            "HISTORY_PAGE_BUDGET"
        );
        let writes = std::cell::Cell::new(0);
        assert_eq!(
            page.encode_for_commit(encoded.len(), &|| {
                writes.set(writes.get() + 1);
                writes.get() == 8
            })
            .unwrap_err()
            .0,
            "HISTORY_CANCELLED"
        );
        let prepared = queue
            .prepare_page(&claim, page.clone(), now, HistoryPageOrigin::Caller)
            .unwrap();
        assert_eq!(queue.status().unwrap().records, 0);
        queue.cancel(&claim, now).unwrap();
        let replacement = queue.claim(now).unwrap().unwrap();
        assert_eq!(replacement.from, claim.from);
        assert!(replacement.attempt > claim.attempt);
        assert_eq!(
            queue.commit_prepared_page(prepared, now).unwrap_err().0,
            "HISTORY_STALE_CLAIM"
        );
        assert_eq!(queue.status().unwrap().records, 0);
        let prepared = queue
            .prepare_page(&replacement, page, now, HistoryPageOrigin::Caller)
            .unwrap();
        let guard = db.lock().unwrap();
        assert_eq!(
            queue.commit_prepared_page(prepared.clone(), now).unwrap_err().0,
            "HISTORY_OWNER_BUSY"
        );
        drop(guard);
        let fresh = queue.commit_prepared_page(prepared, now).unwrap();
        assert_eq!(queue.status().unwrap().records, 1);
        assert!(fresh.committed.is_some());
        let mut retained = queue.archive_candidates(1).unwrap().unwrap().pages;
        let retained = retained.pop().unwrap().unwrap();
        assert!(retained.committed.is_none());
        assert!(retained.index.is_some());
        let fresh = queue.prepare_archive(fresh, now).unwrap();
        let retained = queue.prepare_archive(retained, now).unwrap();
        assert_eq!(fresh.manifest, retained.manifest);
        assert_eq!(fresh.edges, retained.edges);
        assert_eq!(fresh.payload, retained.payload);
        let mut corrupt = queue.archive_candidates(1).unwrap().unwrap().pages.pop().unwrap().unwrap();
        let mut damaged = corrupt.payload.to_vec();
        damaged[0] ^= 1;
        corrupt.payload = damaged.into();
        assert_eq!(queue.prepare_archive(corrupt, now).err().unwrap().0, "HISTORY_CORRUPT");
        drop(queue);
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn retention_deferral_keeps_the_old_cursor_even_at_capacity() {
        for max_jobs in [1, 2] {
            let path = std::env::temp_dir().join(format!(
                "xone-retention-deferral-{}-{max_jobs}-{}",
                std::process::id(),
                xone_observability::now_ms()
            ));
            let db = Arc::new(Mutex::new(
                Store::open(&path, "chain-parser-rust", 1).unwrap(),
            ));
            let limits = HistoryLimits {
                max_jobs,
                lease_ms: 60_000,
                ..HistoryLimits::default()
            };
            let registration =
                HistoryRegistration::new("solana:test", "genesis", "rpc", true, limits.clone())
                    .unwrap();
            let mut initial = state();
            initial.dataset.source_fingerprint = registration.source_fingerprint.clone();
            initial.tail_from = initial.head.slot;
            let queue = HistoryQueue::open(db.clone(), registration).unwrap();
            {
                let mut db = db.lock().unwrap();
                initial.session = db.scope_session;
                save(&mut db, &initial, &limits).unwrap();
            }
            let now = xone_observability::now_ms();
            let old = queue.claim(now).unwrap().unwrap();
            assert_eq!((old.from, old.to), (1, 2));
            assert_eq!(
                queue.defer_retention(&old, 2, None, now, &|| true).unwrap_err().0,
                "HISTORY_CANCELLED"
            );
            queue.defer_retention(&old, 2, None, now, &|| false).unwrap();
            assert!(queue.defer_retention(&old, 2, None, now, &|| false).is_err());
            let status = queue.status().unwrap();
            assert_eq!(status.jobs.len(), max_jobs);
            assert!(status.covered_ranges.is_empty());
            let older = status.jobs.iter().find(|job| job.id == old.id).unwrap();
            assert_eq!(older.next, Some(1));
            assert_eq!(older.last_error, "HISTORY_SOURCE_RETENTION");
            let lookahead = queue.claim(now).unwrap();
            assert_eq!(
                lookahead.as_ref().map(|claim| (claim.from, claim.to)),
                (max_jobs == 2).then_some((2, 2))
            );
            if let Some(claim) = lookahead {
                assert!(claim.lease_until_ms > older.due_ms);
                assert!(queue.claim(older.due_ms).unwrap().is_none());
                queue
                    .retry(&claim, older.due_ms, "HISTORY_SOURCE_DEADLINE")
                    .unwrap();
            }
            let retried = queue.claim(older.due_ms).unwrap().unwrap();
            assert_eq!(
                (retried.from, retried.to),
                (1, if max_jobs == 1 { 2 } else { 1 })
            );
            assert_eq!(retried.id, old.id);
            assert!(retried.attempt > old.attempt);
            drop(queue);
            drop(db);
            std::fs::remove_dir_all(path).unwrap();
        }
    }

    #[test]
    fn persisted_state_rejects_overlapping_coverage() {
        let mut s = state();
        s.records = 2;
        s.bytes = 2;
        s.covered = vec![
            Gap {
                from: 1,
                to: 3,
                reason: "a".into(),
            },
            Gap {
                from: 3,
                to: 4,
                reason: "b".into(),
            },
        ];
        assert_eq!(
            validate_state(&s).unwrap_err().0,
            "HISTORY_RECONCILE_REQUIRED"
        );
    }

    #[test]
    fn persisted_state_rejects_unleased_running_job() {
        let mut s = state();
        s.jobs.values_mut().next().unwrap().phase = HistoryPhase::Running;
        assert_eq!(
            validate_state(&s).unwrap_err().0,
            "HISTORY_RECONCILE_REQUIRED"
        );
    }

    #[test]
    fn oversized_or_invalid_queue_remains_isolated_during_online_recovery() {
        for oversized in [false, true] {
            let path = std::env::temp_dir().join(format!(
                "xone-history-queue-recovery-{}-{oversized}",
                std::process::id()
            ));
            let snapshot = crate::owner_baseline::snapshot(1_000);
            let registration = HistoryRegistration::new(
                &snapshot.reference.block.chain_key,
                "test-genesis",
                "http://127.0.0.1:1",
                true,
                HistoryLimits {
                    max_queue_bytes: 4096,
                    ..HistoryLimits::default()
                },
            )
            .unwrap();
            let open = || {
                Store::open(
                    &path,
                    &snapshot.reference.owner_service,
                    snapshot.reference.owner_assignment_version,
                )
                .unwrap()
            };
            let mut bad_state = state();
            if !oversized {
                bad_state.jobs.values_mut().next().unwrap().next = Some(3);
            }
            let mut raw = serde_json::to_vec(&bad_state).unwrap();
            if oversized {
                raw.resize(4097, b' ');
            }
            {
                let store = open();
                store.db.put(KEY, &raw).unwrap();
            }
            let db = Arc::new(Mutex::new(open()));
            let queue = HistoryQueue::open(db.clone(), registration).unwrap();
            assert_eq!(queue.status().unwrap_err().0, "HISTORY_RECONCILE_REQUIRED");
            assert_eq!(
                queue.claim(1000).unwrap_err().0,
                "HISTORY_RECONCILE_REQUIRED"
            );
            let mut store = db.lock().unwrap();
            store.publish_baseline(snapshot.clone()).unwrap();
            assert_eq!(store.current(), Some(snapshot));
            assert_eq!(store.db.get(KEY).unwrap().unwrap(), raw);
            drop(store);
            drop(queue);
            drop(db);
            std::fs::remove_dir_all(path).unwrap();
        }
    }
}
