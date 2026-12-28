//! Retained gap declarations from locally applied Kafka baselines.
use super::Store;
use rocksdb::{WriteBatch, WriteOptions};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use xone_domain::{err, hash, Gap, HistoryGapArchiveRef, Result, Snapshot, SnapshotRef};
use xone_kafka_transport::Cursor;

const STATE_KEY: &[u8] = b"history-gap-ledger/v1/state";
const IMPORT_KEY: &[u8] = b"history-gap-ledger/v1/import";
const SEAL_KEY: &[u8] = b"history-gap-ledger/v1/seal";
const AVAILABLE_KEY: &[u8] = b"history-gap-ledger/v1/available";
const KEY_PREFIX: &[u8] = b"history-gap-ledger/v1/";
const MAX_PAGE_RECORDS: usize = 128;
const MAX_PAGE_BYTES: usize = 8 << 20;
const PAGE_ENVELOPE_BYTES: usize = 1024;
const MAX_STATE_BYTES: usize = 8 << 10;
const MAX_CHUNK_GAPS: usize = 32;
const TARGET_CHUNK_BYTES: usize = 64 << 10;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerPin {
    pub ordinal: u64,
    pub sha256: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerRecord {
    pub ordinal: u64,
    pub reference: SnapshotRef,
    pub cursor: Cursor,
    pub gap: Gap,
    pub previous: Option<LedgerPin>,
    pub sha256: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerPage {
    pub pin: Option<LedgerPin>,
    pub records: Vec<LedgerRecord>,
    pub next_after: Option<u64>,
    pub pending: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct State {
    chain_key: String,
    head: Option<LedgerPin>,
    last_input_sha256: Option<String>,
    queued: u64,
    indexed: u64,
    next_chunk: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    awaiting_archive: Option<AwaitingArchive>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AwaitingArchive {
    pin: LedgerPin,
    reference: SnapshotRef,
    cursor: Cursor,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerImportProgress {
    pub pin: LedgerPin,
    pub next_through: Option<LedgerPin>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImportState {
    chain_key: String,
    pin: LedgerPin,
    next_through: LedgerPin,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AvailableArchive {
    chain_key: String,
    pin: LedgerPin,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingInput {
    reference: SnapshotRef,
    cursor: Cursor,
    chunks: usize,
    sha256: String,
}

impl PendingInput {
    fn fingerprint(&self, sequence: u64) -> Result<String> {
        hash(&(1u32, sequence, &self.reference, &self.cursor, self.chunks))
    }
}

#[derive(Serialize)]
struct PendingChunkRef<'a> {
    sha256: String,
    gaps: &'a [Gap],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingChunk {
    sha256: String,
    gaps: Vec<Gap>,
}

impl LedgerRecord {
    fn fingerprint(&self) -> Result<String> {
        hash(&(
            1u32,
            self.ordinal,
            &self.reference,
            &self.cursor,
            &self.gap,
            &self.previous,
        ))
    }

    fn pin(&self) -> LedgerPin {
        LedgerPin {
            ordinal: self.ordinal,
            sha256: self.sha256.clone(),
        }
    }
}

fn scope_fingerprint(reference: &SnapshotRef) -> Result<String> {
    hash(&(
        &reference.block.chain_key,
        &reference.owner_service,
        reference.owner_assignment_version,
        reference.canonical_epoch,
        reference.schema_version,
        &reference.adapter_set_hash,
        &reference.scope_hash,
    ))
}

fn record_key(ordinal: u64) -> String {
    format!("history-gap-ledger/v1/record/{ordinal:020}")
}

fn input_key(sequence: u64) -> String {
    format!("history-gap-ledger/v1/input/{sequence:020}")
}

fn chunk_key(sequence: u64, chunk: usize) -> String {
    format!("history-gap-ledger/v1/chunk/{sequence:020}/{chunk:020}")
}

fn seen_key(scope: &str, gap: &Gap) -> Result<String> {
    Ok(format!("history-gap-ledger/v1/seen/{scope}/{}", hash(gap)?))
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_pin(pin: &LedgerPin) -> bool {
    pin.ordinal > 0 && valid_digest(&pin.sha256)
}

fn kafka_cursor(cursor: &Cursor) -> bool {
    cursor.partition == 0
        && cursor.offset > 0
        && !cursor.topic.is_empty()
        && cursor.topic.len() <= 249
        && !matches!(cursor.topic.as_str(), "." | "..")
        && cursor
            .topic
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn load_state(store: &Store, expected_chain: &str) -> Result<Option<State>> {
    let raw = store
        .db
        .get_pinned(STATE_KEY)
        .map_err(|_| err("ROCKSDB_READ"))?;
    let import = load_import(store, expected_chain)?;
    let Some(raw) = raw else {
        if import.is_some() {
            return Ok(None);
        }
        if has_prefix(store, KEY_PREFIX)? {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        return Ok(None);
    };
    let bytes = &raw;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
    }
    let state: State =
        serde_json::from_slice(&bytes).map_err(|_| err("HISTORY_GAP_LEDGER_CORRUPT"))?;
    if state.chain_key != expected_chain
        || state.head.as_ref().is_some_and(|head| !valid_pin(head))
        || state
            .last_input_sha256
            .as_ref()
            .is_some_and(|digest| !valid_digest(digest))
        || (state.queued == 0
            && ((state.head.is_none() && state.awaiting_archive.is_none())
                || state.last_input_sha256.is_some()))
        || (state.queued != 0 && state.last_input_sha256.is_none())
        || state.indexed > state.queued
        || (state.indexed == state.queued && state.next_chunk != 0)
    {
        return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
    }
    match &state.awaiting_archive {
        Some(awaiting) => {
            if state.head.is_some()
                || state.indexed != 0
                || state.next_chunk != 0
                || !valid_pin(&awaiting.pin)
                || !valid_awaiting_anchor(
                    store,
                    expected_chain,
                    &awaiting.reference,
                    &awaiting.cursor,
                )
                || import.is_some_and(|import| import.pin != awaiting.pin)
            {
                return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
            }
        }
        None if import.is_some() => return Err(err("HISTORY_GAP_LEDGER_CORRUPT")),
        None => {}
    }
    Ok(Some(state))
}

fn has_prefix(store: &Store, prefix: &[u8]) -> Result<bool> {
    let mut rows = store.db.raw_iterator();
    rows.seek(prefix);
    let present = rows.key().is_some_and(|key| key.starts_with(prefix));
    rows.status().map_err(|_| err("ROCKSDB_READ"))?;
    Ok(present)
}

fn load_import(store: &Store, expected_chain: &str) -> Result<Option<ImportState>> {
    load_transfer(store, expected_chain, IMPORT_KEY)
}

fn load_transfer(store: &Store, expected_chain: &str, key: &[u8]) -> Result<Option<ImportState>> {
    let raw = store.db.get_pinned(key).map_err(|_| err("ROCKSDB_READ"))?;
    raw.map(|raw| {
        if raw.len() > PAGE_ENVELOPE_BYTES {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        let state: ImportState =
            serde_json::from_slice(&raw).map_err(|_| err("HISTORY_GAP_LEDGER_CORRUPT"))?;
        if state.chain_key != expected_chain
            || !valid_pin(&state.pin)
            || !valid_pin(&state.next_through)
            || state.next_through.ordinal >= state.pin.ordinal
        {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        Ok(state)
    })
    .transpose()
}

fn load_available(store: &Store, chain: &str) -> Result<Option<LedgerPin>> {
    let raw = store
        .db
        .get_pinned(AVAILABLE_KEY)
        .map_err(|_| err("ROCKSDB_READ"))?;
    raw.map(|raw| {
        if raw.len() > PAGE_ENVELOPE_BYTES {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        let available: AvailableArchive =
            serde_json::from_slice(&raw).map_err(|_| err("HISTORY_GAP_LEDGER_CORRUPT"))?;
        if available.chain_key != chain || !valid_pin(&available.pin) {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        Ok(available.pin)
    })
    .transpose()
}

fn mark_available(
    store: &Store,
    batch: &mut WriteBatch,
    chain: &str,
    pin: &LedgerPin,
) -> Result<()> {
    if let Some(old) = load_available(store, chain)? {
        if old.ordinal == pin.ordinal && old != *pin {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        if old.ordinal >= pin.ordinal {
            return Ok(());
        }
    }
    put_json(
        batch,
        AVAILABLE_KEY,
        &AvailableArchive {
            chain_key: chain.into(),
            pin: pin.clone(),
        },
    )
}

pub fn check_import_ready(store: &Store, expected_chain: &str) -> Result<()> {
    if load_import(store, expected_chain)?.is_some() && load_state(store, expected_chain)?.is_none()
    {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_PENDING"));
    }
    Ok(())
}

fn valid_awaiting_anchor(
    store: &Store,
    chain: &str,
    reference: &SnapshotRef,
    cursor: &Cursor,
) -> bool {
    reference.block.chain_key == chain
        && chain.starts_with("solana:")
        && reference.owner_service == store.owner
        && (1..=store.assignment).contains(&reference.owner_assignment_version)
        && reference.journal_seq > 0
        && kafka_cursor(cursor)
}

pub(super) fn remember_committed_archive(
    store: &mut Store,
    reference: &SnapshotRef,
    cursor: &Cursor,
    archive: &HistoryGapArchiveRef,
) -> Result<()> {
    if store.uncertain {
        return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
    }
    let chain = &reference.block.chain_key;
    archive.validate(chain)?;
    if !valid_awaiting_anchor(store, chain, reference, cursor) {
        return Err(err("HISTORY_GAP_LEDGER_PIN_MISMATCH"));
    }
    check_import_ready(store, chain)?;
    let pin = LedgerPin {
        ordinal: archive.through,
        sha256: archive.sha256.clone(),
    };
    if let Some(state) = load_state(store, chain)? {
        if let Some(awaiting) = state.awaiting_archive {
            // The first observed physical commit anchors the queued suffix.
            // Reopening this writer must never move that anchor forward.
            if awaiting.pin != pin
                || !position_at_or_before(&awaiting.reference, &awaiting.cursor, reference, cursor)
            {
                return Err(err("HISTORY_GAP_LEDGER_PIN_MISMATCH"));
            }
        } else {
            let record = installed_archive_tip(store, reference, archive)?;
            if !position_at_or_before(&record.reference, &record.cursor, reference, cursor) {
                return Err(err("HISTORY_GAP_LEDGER_PIN_MISMATCH"));
            }
        }
        return Ok(());
    }
    let state = State {
        chain_key: chain.clone(),
        head: None,
        last_input_sha256: None,
        queued: 0,
        indexed: 0,
        next_chunk: 0,
        awaiting_archive: Some(AwaitingArchive {
            pin,
            reference: reference.clone(),
            cursor: cursor.clone(),
        }),
    };
    let mut batch = WriteBatch::default();
    put_json(&mut batch, STATE_KEY, &state)?;
    store.owner_write(batch)
}

pub(crate) fn restored_floor(
    store: &Store,
    expected_chain: &str,
) -> Result<Option<(SnapshotRef, Cursor)>> {
    if store.uncertain {
        return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
    }
    if store.previous.is_some() {
        return Ok(None);
    }
    let Some(state) = load_state(store, expected_chain)? else {
        return Ok(None);
    };
    let Some(head) = state.head.filter(|_| state.last_input_sha256.is_none()) else {
        return Ok(None);
    };
    let (record, _) = read_record(store, expected_chain, head.ordinal)?;
    if record.pin() != head {
        return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
    }
    Ok(Some((record.reference, record.cursor)))
}

pub(super) fn stage(
    store: &Store,
    snapshot: &Snapshot,
    kind: &str,
    cursor: Option<&Cursor>,
    batch: &mut WriteBatch,
) -> Result<()> {
    let Some(cursor) = cursor.filter(|cursor| !cursor.topic.starts_with("local-owner/")) else {
        if snapshot.history_gap_archive.is_some()
            && load_state(store, &snapshot.reference.block.chain_key)?
                .is_some_and(|state| state.awaiting_archive.is_some())
        {
            return Err(err("HISTORY_GAP_LEDGER_PREFIX_UNAVAILABLE"));
        }
        return Ok(());
    };
    if !matches!(kind, "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT")
        || snapshot.history_gaps.is_empty()
    {
        return Ok(());
    }
    if !kafka_cursor(cursor) {
        return Err(err("HISTORY_GAP_LEDGER_CURSOR_INVALID"));
    }
    let scope = scope_fingerprint(&snapshot.reference)?;
    let input = hash(&(&scope, &snapshot.history_gaps))?;
    let state = load_state(store, &snapshot.reference.block.chain_key)?;
    if let Some(awaiting) = state
        .as_ref()
        .and_then(|state| state.awaiting_archive.as_ref())
    {
        if !position_at_or_before(
            &awaiting.reference,
            &awaiting.cursor,
            &snapshot.reference,
            cursor,
        ) {
            return Err(err("HISTORY_GAP_LEDGER_COMMIT_ORDER"));
        }
    }
    if state
        .as_ref()
        .is_some_and(|old| old.last_input_sha256.as_deref() == Some(input.as_str()))
    {
        return Ok(());
    }

    // Skip the preceding list only when its durable input digest matches.
    let previous_gaps = store.previous_history_gaps();
    let mut remaining = snapshot.history_gaps.as_slice();
    if let Some((old, previous)) = state.as_ref().zip(store.previous()) {
        if remaining.starts_with(previous_gaps)
            && scope_fingerprint(&previous)? == scope
            && Some(hash(&(&scope, previous_gaps))?) == old.last_input_sha256
        {
            remaining = &remaining[previous_gaps.len()..];
        }
    }

    let mut state = state.unwrap_or_else(|| State {
        chain_key: snapshot.reference.block.chain_key.clone(),
        head: None,
        last_input_sha256: None,
        queued: 0,
        indexed: 0,
        next_chunk: 0,
        awaiting_archive: None,
    });
    let sequence = state
        .queued
        .checked_add(1)
        .ok_or_else(|| err("HISTORY_GAP_LEDGER_SEQUENCE_OVERFLOW"))?;
    let mut pending = PendingInput {
        reference: snapshot.reference.clone(),
        cursor: cursor.clone(),
        chunks: 0,
        sha256: String::new(),
    };
    while !remaining.is_empty() {
        let mut bytes = 0usize;
        let mut end = 0;
        for gap in remaining.iter().take(MAX_CHUNK_GAPS) {
            // JSON escaping may use six bytes per original byte.
            bytes = bytes.saturating_add(gap.reason.len().saturating_mul(6).saturating_add(100));
            if end > 0 && bytes > TARGET_CHUNK_BYTES {
                break;
            }
            end += 1;
        }
        let (gaps, rest) = remaining.split_at(end);
        let chunk = PendingChunkRef {
            sha256: chunk_fingerprint(sequence, pending.chunks, &pending, gaps)?,
            gaps,
        };
        put_json(batch, chunk_key(sequence, pending.chunks), &chunk)?;
        pending.chunks += 1;
        remaining = rest;
    }
    pending.sha256 = pending.fingerprint(sequence)?;
    put_json(batch, input_key(sequence), &pending)?;
    state.last_input_sha256 = Some(input);
    state.queued = sequence;
    put_json(batch, STATE_KEY, &state)
}

fn chunk_fingerprint(
    sequence: u64,
    index: usize,
    input: &PendingInput,
    gaps: &[Gap],
) -> Result<String> {
    hash(&(1u32, sequence, index, &input.reference, &input.cursor, gaps))
}

fn put_json(batch: &mut WriteBatch, key: impl AsRef<[u8]>, value: &impl Serialize) -> Result<()> {
    batch.put(
        key,
        serde_json::to_vec(value).map_err(|_| err("HISTORY_GAP_LEDGER_ENCODING"))?,
    );
    Ok(())
}

/// Advance one persisted input chunk. Duplicate markers, rolling records and
/// removal of that chunk become visible in one synchronous database batch.
pub(crate) fn index_pending(store: &mut Store, expected_chain: &str) -> Result<bool> {
    if store.uncertain {
        return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
    }
    let Some(mut state) = load_state(store, expected_chain)? else {
        return Ok(false);
    };
    if state.awaiting_archive.is_some() || state.indexed == state.queued {
        return Ok(false);
    }
    let sequence = state.indexed + 1;
    let pending_key = input_key(sequence);
    let pending: PendingInput = load_pending(store, &pending_key)?;
    if state.next_chunk >= pending.chunks
        || pending.reference.block.chain_key != state.chain_key
        || pending.reference.journal_seq == 0
        || !kafka_cursor(&pending.cursor)
        || pending.sha256 != pending.fingerprint(sequence)?
    {
        return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
    }
    let key = chunk_key(sequence, state.next_chunk);
    let chunk: PendingChunk = load_pending(store, &key)?;
    if !(1..=MAX_CHUNK_GAPS).contains(&chunk.gaps.len())
        || chunk.sha256 != chunk_fingerprint(sequence, state.next_chunk, &pending, &chunk.gaps)?
    {
        return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
    }

    let scope = scope_fingerprint(&pending.reference)?;
    let old_ordinal = state.head.as_ref().map_or(0, |pin| pin.ordinal);
    let mut seen_in_batch = BTreeSet::new();
    let mut batch = WriteBatch::default();
    for gap in chunk.gaps {
        let seen_key = seen_key(&scope, &gap)?;
        if !seen_in_batch.insert(seen_key.clone()) {
            continue;
        }
        if let Some(raw) = store
            .db
            .get_pinned(&seen_key)
            .map_err(|_| err("ROCKSDB_READ"))?
        {
            let ordinal = u64::from_be_bytes(
                raw[..]
                    .try_into()
                    .map_err(|_| err("HISTORY_GAP_LEDGER_CORRUPT"))?,
            );
            if ordinal == 0 || ordinal > old_ordinal {
                return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
            }
            continue;
        }
        let ordinal = state
            .head
            .as_ref()
            .map_or(0, |pin| pin.ordinal)
            .checked_add(1)
            .ok_or_else(|| err("HISTORY_GAP_LEDGER_SEQUENCE_OVERFLOW"))?;
        let mut record = LedgerRecord {
            ordinal,
            reference: pending.reference.clone(),
            cursor: pending.cursor.clone(),
            gap,
            previous: state.head.take(),
            sha256: String::new(),
        };
        if record
            .previous
            .as_ref()
            .is_some_and(|pin| pin.ordinal == old_ordinal)
        {
            // Only the first new row needs a DB look-up. Every subsequent row
            // in this chunk is from the exact same baseline and Kafka cursor.
            let (earlier, _) = read_record(store, expected_chain, old_ordinal)?;
            if !consecutive_records(&earlier, &record) {
                return Err(err("HISTORY_GAP_LEDGER_COMMIT_ORDER"));
            }
        }
        record.sha256 = record.fingerprint()?;
        put_json(&mut batch, record_key(ordinal), &record)?;
        batch.put(seen_key, ordinal.to_be_bytes());
        state.head = Some(record.pin());
    }
    batch.delete(key);
    state.next_chunk += 1;
    if state.next_chunk == pending.chunks {
        batch.delete(pending_key);
        state.next_chunk = 0;
        state.indexed = sequence;
    }
    put_json(&mut batch, STATE_KEY, &state)?;
    let mut sync = WriteOptions::default();
    sync.set_sync(true);
    store
        .db
        .write_opt(batch, &sync)
        .map_err(|_| err("HISTORY_GAP_LEDGER_INDEX_WRITE"))?;
    Ok(true)
}

fn load_pending<T: serde::de::DeserializeOwned>(store: &Store, key: &str) -> Result<T> {
    let raw = store
        .db
        .get_pinned(key)
        .map_err(|_| err("ROCKSDB_READ"))?
        .ok_or_else(|| err("HISTORY_GAP_LEDGER_CORRUPT"))?;
    if raw.len() > MAX_PAGE_BYTES {
        // Keep anomalously large historical input pending without loading it
        // into the worker or changing what the owner already committed.
        return Err(err("HISTORY_GAP_LEDGER_INPUT_LIMIT"));
    }
    serde_json::from_slice(&raw).map_err(|_| err("HISTORY_GAP_LEDGER_CORRUPT"))
}

fn read_record(store: &Store, expected_chain: &str, ordinal: u64) -> Result<(LedgerRecord, usize)> {
    let raw = store
        .db
        .get_pinned(record_key(ordinal))
        .map_err(|_| err("ROCKSDB_READ"))?
        .ok_or_else(|| err("HISTORY_GAP_LEDGER_CORRUPT"))?;
    if raw.len() >= MAX_PAGE_BYTES - PAGE_ENVELOPE_BYTES {
        return Err(err("HISTORY_GAP_LEDGER_PAGE_LIMIT"));
    }
    let record: LedgerRecord =
        serde_json::from_slice(&raw).map_err(|_| err("HISTORY_GAP_LEDGER_CORRUPT"))?;
    validate_record(expected_chain, ordinal, &record)?;
    Ok((record, raw.len()))
}

fn validate_record(expected_chain: &str, ordinal: u64, record: &LedgerRecord) -> Result<()> {
    if record.ordinal != ordinal
        || record.reference.block.chain_key != expected_chain
        || record.reference.journal_seq == 0
        || !kafka_cursor(&record.cursor)
        || record.previous.as_ref().map_or(ordinal != 1, |pin| {
            !valid_pin(pin) || pin.ordinal.checked_add(1) != Some(ordinal)
        })
        || record.sha256 != record.fingerprint()?
    {
        return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
    }
    Ok(())
}

fn consecutive_records(earlier: &LedgerRecord, later: &LedgerRecord) -> bool {
    later.previous.as_ref() == Some(&earlier.pin())
        && position_at_or_before(
            &earlier.reference,
            &earlier.cursor,
            &later.reference,
            &later.cursor,
        )
}

fn position_at_or_before(
    earlier: &SnapshotRef,
    earlier_cursor: &Cursor,
    later: &SnapshotRef,
    later_cursor: &Cursor,
) -> bool {
    (earlier == later && earlier_cursor == later_cursor)
        || (earlier.journal_seq < later.journal_seq
            && earlier_cursor.topic == later_cursor.topic
            && earlier_cursor.partition == later_cursor.partition
            && earlier_cursor.offset < later_cursor.offset)
}

fn validate_import_records(
    expected_chain: &str,
    pin: &LedgerPin,
    records: &[LedgerRecord],
) -> Result<Vec<Vec<u8>>> {
    if !valid_pin(pin) || records.is_empty() {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"));
    }
    if records.len() > MAX_PAGE_RECORDS {
        return Err(err("HISTORY_GAP_LEDGER_PAGE_LIMIT"));
    }
    let mut size = PAGE_ENVELOPE_BYTES;
    let mut encoded_rows = Vec::with_capacity(records.len());
    for record in records {
        if record.ordinal == 0 || record.ordinal > pin.ordinal {
            return Err(err("HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"));
        }
        validate_record(expected_chain, record.ordinal, record)
            .map_err(|_| err("HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"))?;
        let encoded = serde_json::to_vec(record).map_err(|_| err("HISTORY_GAP_LEDGER_ENCODING"))?;
        size = size.saturating_add(encoded.len()).saturating_add(1);
        if size > MAX_PAGE_BYTES {
            return Err(err("HISTORY_GAP_LEDGER_PAGE_LIMIT"));
        }
        encoded_rows.push(encoded);
    }
    if !records
        .windows(2)
        .all(|pair| consecutive_records(&pair[0], &pair[1]))
    {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"));
    }
    Ok(encoded_rows)
}

fn verify_present_records(store: &Store, chain: &str, records: &[LedgerRecord]) -> Result<()> {
    for record in records {
        if read_record(store, chain, record.ordinal)?.0 != *record {
            return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"));
        }
    }
    Ok(())
}

/// Import ascending rows one reverse page at a time. The pinned successor
/// proves each page before it is written, and no prefix is visible until the
/// import reaches ordinal one.
pub fn import_page(
    store: &mut Store,
    expected_chain: &str,
    pin: &LedgerPin,
    records: &[LedgerRecord],
) -> Result<LedgerImportProgress> {
    if store.uncertain {
        return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
    }
    let encoded_rows = validate_import_records(expected_chain, pin, records)?;
    let first = &records[0];
    let last = &records[records.len() - 1];
    let mut state = load_state(store, expected_chain)?;
    let awaiting = state
        .as_ref()
        .and_then(|state| state.awaiting_archive.as_ref());
    if let Some(awaiting) = awaiting {
        if awaiting.pin != *pin {
            return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"));
        }
        if last.ordinal == pin.ordinal
            && !position_at_or_before(
                &last.reference,
                &last.cursor,
                &awaiting.reference,
                &awaiting.cursor,
            )
        {
            return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"));
        }
    } else if let Some(state) = &state {
        // The requested archive can be an older, immutable prefix of a
        // local ledger which already includes newer confirmed declarations.
        if state
            .head
            .as_ref()
            .is_none_or(|head| pin.ordinal > head.ordinal)
            || read_record(store, expected_chain, pin.ordinal)?.0.pin() != *pin
        {
            return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"));
        }
        verify_present_records(store, expected_chain, records)?;
        return Ok(LedgerImportProgress {
            pin: pin.clone(),
            next_through: None,
        });
    }

    if awaiting.is_none()
        && (store.previous.is_some()
            || store.cursor.is_some()
            || store
                .db
                .get_pinned(b"online/prepared")
                .map_err(|_| err("ROCKSDB_READ"))?
                .is_some()
            || has_prefix(store, b"journal/")?)
    {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_NOT_COLD"));
    }
    let import = load_import(store, expected_chain)?;
    let frontier = match import.as_ref() {
        Some(existing) if existing.pin == *pin => &existing.next_through,
        Some(_) => return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT")),
        None => pin,
    };
    if first.ordinal > frontier.ordinal {
        verify_present_records(store, expected_chain, records)?;
        return Ok(LedgerImportProgress {
            pin: pin.clone(),
            next_through: Some(frontier.clone()),
        });
    }
    if last.ordinal != frontier.ordinal {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"));
    }
    if last.pin() != *frontier {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"));
    }
    if last.ordinal < pin.ordinal {
        let (later, _) = read_record(store, expected_chain, last.ordinal + 1)?;
        if !consecutive_records(last, &later) {
            return Err(err("HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"));
        }
    }

    let mut batch = WriteBatch::default();
    let mut distinct = BTreeSet::new();
    for (record, encoded) in records.iter().zip(encoded_rows) {
        let key = record_key(record.ordinal);
        let seen = seen_key(&scope_fingerprint(&record.reference)?, &record.gap)?;
        if !distinct.insert(seen.clone())
            || store
                .db
                .get_pinned(&key)
                .map_err(|_| err("ROCKSDB_READ"))?
                .is_some()
            || store
                .db
                .get_pinned(&seen)
                .map_err(|_| err("ROCKSDB_READ"))?
                .is_some()
        {
            return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"));
        }
        batch.put(key, encoded);
        batch.put(seen, record.ordinal.to_be_bytes());
    }

    let next_through = first.previous.clone();
    if let Some(next) = &next_through {
        put_json(
            &mut batch,
            IMPORT_KEY,
            &ImportState {
                chain_key: expected_chain.into(),
                pin: pin.clone(),
                next_through: next.clone(),
            },
        )?;
    } else {
        let mut installed = state.take().unwrap_or_else(|| State {
            chain_key: expected_chain.into(),
            head: None,
            last_input_sha256: None,
            queued: 0,
            indexed: 0,
            next_chunk: 0,
            awaiting_archive: None,
        });
        installed.head = Some(pin.clone());
        installed.awaiting_archive = None;
        put_json(&mut batch, STATE_KEY, &installed)?;
        mark_available(store, &mut batch, expected_chain, pin)?;
        batch.delete(IMPORT_KEY);
    }
    let mut sync = WriteOptions::default();
    sync.set_sync(true);
    store
        .db
        .write_opt(batch, &sync)
        .map_err(|_| err("HISTORY_GAP_LEDGER_IMPORT_WRITE"))?;
    Ok(LedgerImportProgress {
        pin: pin.clone(),
        next_through,
    })
}

/// Allow imports on an online-configured Store only when a real Kafka commit
/// has established the missing prefix. Installed pages can be retried safely.
pub(super) fn import_waiting_archive_page(
    store: &mut Store,
    expected_chain: &str,
    pin: &LedgerPin,
    records: &[LedgerRecord],
) -> Result<LedgerImportProgress> {
    if store.uncertain {
        return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
    }
    let state = load_state(store, expected_chain)?;
    if state.is_none_or(|state| state.awaiting_archive.is_none() && state.head.is_none()) {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_NOT_WAITING"));
    }
    import_page(store, expected_chain, pin, records)
}

/// Certify an independently retained archive against the exact local ledger.
/// A reverse page must reach the recorded frontier before it can advance it.
pub fn seal_archive_page(
    store: &mut Store,
    chain: &str,
    pin: &LedgerPin,
    records: &[LedgerRecord],
) -> Result<LedgerImportProgress> {
    if store.uncertain {
        return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
    }
    validate_import_records(chain, pin, records)?;
    let head = load_state(store, chain)?
        .and_then(|state| state.head)
        .ok_or_else(|| err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"))?;
    if pin.ordinal > head.ordinal || read_record(store, chain, pin.ordinal)?.0.pin() != *pin {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT"));
    }
    verify_present_records(store, chain, records)?;
    if load_available(store, chain)?.is_some_and(|available| available.ordinal >= pin.ordinal) {
        return Ok(LedgerImportProgress {
            pin: pin.clone(),
            next_through: None,
        });
    }
    let seal = load_transfer(store, chain, SEAL_KEY)?;
    let frontier = match seal.as_ref() {
        Some(seal) if seal.pin == *pin => &seal.next_through,
        Some(_) => return Err(err("HISTORY_GAP_LEDGER_IMPORT_CONFLICT")),
        None => pin,
    };
    if records[0].ordinal > frontier.ordinal {
        return Ok(LedgerImportProgress {
            pin: pin.clone(),
            next_through: Some(frontier.clone()),
        });
    }
    if records[records.len() - 1].pin() != *frontier {
        return Err(err("HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"));
    }
    let next_through = records[0].previous.clone();
    let mut batch = WriteBatch::default();
    if let Some(next) = &next_through {
        put_json(
            &mut batch,
            SEAL_KEY,
            &ImportState {
                chain_key: chain.into(),
                pin: pin.clone(),
                next_through: next.clone(),
            },
        )?;
    } else {
        mark_available(store, &mut batch, chain, pin)?;
        batch.delete(SEAL_KEY);
    }
    let mut sync = WriteOptions::default();
    sync.set_sync(true);
    store
        .db
        .write_opt(batch, &sync)
        .map_err(|_| err("HISTORY_GAP_LEDGER_IMPORT_WRITE"))?;
    Ok(LedgerImportProgress {
        pin: pin.clone(),
        next_through,
    })
}

fn installed_archive_tip(
    store: &Store,
    reference: &SnapshotRef,
    archive: &HistoryGapArchiveRef,
) -> Result<LedgerRecord> {
    let chain = &reference.block.chain_key;
    if load_available(store, chain)?.is_none_or(|available| available.ordinal < archive.through) {
        return Err(err("HISTORY_GAP_LEDGER_PREFIX_UNAVAILABLE"));
    }
    let (record, _) = read_record(store, chain, archive.through)?;
    if record.sha256 != archive.sha256
        || record.reference.journal_seq > reference.journal_seq
        || (record.reference.journal_seq == reference.journal_seq && record.reference != *reference)
    {
        return Err(err("HISTORY_GAP_LEDGER_PIN_MISMATCH"));
    }
    Ok(record)
}

/// Validate the carried pointer. A true result means the verified prefix is
/// still missing locally and cannot be used to compact the inline declarations.
pub(super) fn require_archive(
    store: &Store,
    reference: &SnapshotRef,
    archive: Option<&HistoryGapArchiveRef>,
) -> Result<bool> {
    let chain = &reference.block.chain_key;
    if let Some(awaiting) = load_state(store, chain)?.and_then(|state| state.awaiting_archive) {
        if archive.is_none_or(|archive| {
            archive.through != awaiting.pin.ordinal || archive.sha256 != awaiting.pin.sha256
        }) || (reference != &awaiting.reference
            && reference.journal_seq <= awaiting.reference.journal_seq)
        {
            return Err(err("HISTORY_GAP_LEDGER_PIN_MISMATCH"));
        }
        return Ok(true);
    }
    if let Some(archive) = archive {
        archive.validate(chain)?;
        installed_archive_tip(store, reference, archive)?;
    }
    Ok(false)
}

pub(super) fn compact(
    store: &Store,
    snapshot: &mut Snapshot,
    floor: Option<&SnapshotRef>,
    prospective_canonical_epoch: u64,
) -> Result<()> {
    let Some(floor) = floor else {
        return Ok(());
    };
    if require_archive(store, floor, snapshot.history_gap_archive.as_ref())?
        || snapshot.history_gaps.is_empty()
    {
        return Ok(());
    }
    let chain = &snapshot.reference.block.chain_key;
    let Some(available) = load_available(store, chain)? else {
        return Ok(());
    };
    let mut prospective = snapshot.reference.clone();
    prospective.canonical_epoch = prospective_canonical_epoch;
    let scope = scope_fingerprint(floor)?;
    if scope_fingerprint(&prospective)? != scope {
        return Ok(());
    }
    let archived = HistoryGapArchiveRef {
        through: available.ordinal,
        sha256: available.sha256,
    };
    installed_archive_tip(store, floor, &archived)?;
    let mut kept = Vec::new();
    let mut removed = false;
    for gap in std::mem::take(&mut snapshot.history_gaps) {
        let key = seen_key(&scope, &gap)?;
        let Some(raw) = store.db.get_pinned(&key).map_err(|_| err("ROCKSDB_READ"))? else {
            kept.push(gap);
            continue;
        };
        let ordinal = u64::from_be_bytes(
            raw[..]
                .try_into()
                .map_err(|_| err("HISTORY_GAP_LEDGER_CORRUPT"))?,
        );
        if ordinal == 0 {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        if ordinal > archived.through {
            kept.push(gap);
            continue;
        }
        let (record, _) = read_record(store, chain, ordinal)?;
        if record.gap != gap || scope_fingerprint(&record.reference)? != scope {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        removed = true;
    }
    snapshot.history_gaps = kept;
    if removed {
        snapshot.history_gap_archive = Some(archived);
    }
    Ok(())
}

/// Read a bounded page through an immutable ledger prefix selected by the pin.
pub(crate) fn read_page(
    store: &Store,
    expected_chain: &str,
    limit: usize,
    after: u64,
    pin: Option<&LedgerPin>,
) -> Result<LedgerPage> {
    if store.uncertain {
        return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
    }
    if !(1..=MAX_PAGE_RECORDS).contains(&limit) {
        return Err(err("HISTORY_GAP_LEDGER_PAGE_LIMIT"));
    }
    if (after > 0 && pin.is_none()) || pin.is_some_and(|pin| !valid_pin(pin) || after > pin.ordinal)
    {
        return Err(err("HISTORY_GAP_LEDGER_PIN_INVALID"));
    }
    let state = load_state(store, expected_chain)?;
    let awaiting = state
        .as_ref()
        .and_then(|state| state.awaiting_archive.as_ref());
    if let (Some(awaiting), Some(pin)) = (awaiting, pin) {
        return if awaiting.pin == *pin {
            Err(err("HISTORY_GAP_LEDGER_PREFIX_PENDING"))
        } else {
            Err(err("HISTORY_GAP_LEDGER_PIN_MISMATCH"))
        };
    }
    let pending = awaiting.is_some()
        || state
            .as_ref()
            .is_some_and(|state| state.indexed < state.queued);
    let head = state.and_then(|state| state.head);
    let through = pin.cloned().or_else(|| head.clone());
    let Some(through) = through else {
        return Ok(LedgerPage {
            pin: None,
            records: Vec::new(),
            next_after: None,
            pending,
        });
    };
    if head.is_none_or(|head| through.ordinal > head.ordinal)
        || read_record(store, expected_chain, through.ordinal)?.0.pin() != through
    {
        return Err(err("HISTORY_GAP_LEDGER_PIN_MISMATCH"));
    }

    let mut previous = if after == 0 {
        None
    } else {
        Some(read_record(store, expected_chain, after)?.0.pin())
    };
    let mut records = Vec::with_capacity(limit);
    let mut bytes = PAGE_ENVELOPE_BYTES;
    let mut ordinal = after;
    while ordinal < through.ordinal && records.len() < limit {
        let (record, encoded_bytes) = read_record(store, expected_chain, ordinal + 1)?;
        if record.previous != previous {
            return Err(err("HISTORY_GAP_LEDGER_CORRUPT"));
        }
        if bytes + encoded_bytes + 1 > MAX_PAGE_BYTES {
            break;
        }
        bytes += encoded_bytes + 1;
        ordinal = record.ordinal;
        previous = Some(record.pin());
        records.push(record);
    }
    let next_after = (ordinal < through.ordinal).then_some(ordinal);
    Ok(LedgerPage {
        pin: Some(through),
        records,
        next_after,
        pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use xone_kafka_transport::Unit;

    #[test]
    fn missing_archive_keeps_the_first_verified_commit_as_its_anchor() {
        let snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json"))
                .unwrap();
        let reference = snapshot.reference;
        let chain = &reference.block.chain_key;
        let cursor = Cursor {
            topic: "test.history-gap-ledger-anchor".into(),
            partition: 0,
            offset: 91,
        };
        let archive = HistoryGapArchiveRef {
            through: 2,
            sha256: "1".repeat(64),
        };
        let pin = LedgerPin {
            ordinal: archive.through,
            sha256: archive.sha256.clone(),
        };
        let path =
            std::env::temp_dir().join(format!("xone-gap-ledger-anchor-{}", std::process::id()));
        let open = || {
            Store::open(
                &path,
                &reference.owner_service,
                reference.owner_assignment_version,
            )
            .unwrap()
        };
        {
            let mut store = open();
            assert_eq!(
                import_waiting_archive_page(&mut store, chain, &pin, &[])
                    .unwrap_err()
                    .0,
                "HISTORY_GAP_LEDGER_IMPORT_NOT_WAITING"
            );
            remember_committed_archive(&mut store, &reference, &cursor, &archive).unwrap();
        }
        {
            let mut store = open();
            let mut next = reference.clone();
            next.journal_seq += 1;
            let mut next_cursor = cursor.clone();
            next_cursor.offset += 1;
            remember_committed_archive(&mut store, &next, &next_cursor, &archive).unwrap();
            let awaiting = load_state(&store, chain)
                .unwrap()
                .unwrap()
                .awaiting_archive
                .unwrap();
            assert_eq!(awaiting.reference, reference);
            assert_eq!(awaiting.cursor, cursor);
            assert_eq!(
                remember_committed_archive(&mut store, &reference, &next_cursor, &archive)
                    .unwrap_err()
                    .0,
                "HISTORY_GAP_LEDGER_PIN_MISMATCH"
            );
            assert_eq!(
                require_archive(&store, &next, None).unwrap_err().0,
                "HISTORY_GAP_LEDGER_PIN_MISMATCH"
            );
            let page = read_page(&store, chain, 1, 0, None).unwrap();
            assert!(page.pending && page.pin.is_none() && page.records.is_empty());
            assert_eq!(
                read_page(&store, chain, 1, 0, Some(&pin)).unwrap_err().0,
                "HISTORY_GAP_LEDGER_PREFIX_PENDING"
            );
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn pending_chunks_resume_from_the_last_committed_index_after_reopen() {
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json"))
                .unwrap();
        snapshot.history_gaps = (1..=(2 * MAX_CHUNK_GAPS as u64 + 3))
            .map(|slot| Gap {
                from: slot,
                to: slot,
                reason: "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN".into(),
            })
            .collect();
        let reference = snapshot.reference.clone();
        let expected_gaps = snapshot.history_gaps.clone();
        let cursor = Cursor {
            topic: "test.history-gap-ledger-reopen".into(),
            partition: 0,
            offset: 91,
        };
        let path =
            std::env::temp_dir().join(format!("xone-gap-ledger-chunks-{}", std::process::id()));
        let open = || {
            Store::open(
                &path,
                &reference.owner_service,
                reference.owner_assignment_version,
            )
            .unwrap()
        };
        let chain = reference.block.chain_key.as_str();
        let pin = {
            let mut store = open();
            store
                .prepare(&Unit {
                    kind: "ONLINE_BASELINE_COMMIT".into(),
                    snapshot,
                    normalized_facts: None,
                })
                .unwrap();
            let prepared = read_page(&store, chain, MAX_PAGE_RECORDS, 0, None).unwrap();
            assert!(!prepared.pending && prepared.pin.is_none());
            store.apply_prepared(cursor.clone()).unwrap();
            let queued = read_page(&store, chain, MAX_PAGE_RECORDS, 0, None).unwrap();
            assert!(queued.pending && queued.pin.is_none());
            let key = input_key(1);
            let original = store.db.get(&key).unwrap().unwrap();
            let mut truncated: PendingInput = serde_json::from_slice(&original).unwrap();
            truncated.chunks -= 1;
            store
                .db
                .put(&key, serde_json::to_vec(&truncated).unwrap())
                .unwrap();
            assert_eq!(
                index_pending(&mut store, chain).unwrap_err().0,
                "HISTORY_GAP_LEDGER_CORRUPT"
            );
            store.db.put(&key, original).unwrap();
            assert!(index_pending(&mut store, chain).unwrap());
            let page = read_page(&store, chain, 1, 0, None).unwrap();
            assert!(page.pending);
            assert_eq!(page.next_after, Some(1));
            let pin = page.pin.unwrap();
            assert_eq!(pin.ordinal, MAX_CHUNK_GAPS as u64);
            pin
        };

        {
            let mut store = open();
            let old = read_page(&store, chain, 1, pin.ordinal - 1, Some(&pin)).unwrap();
            assert!(old.pending);
            assert_eq!(old.records[0].ordinal, pin.ordinal);
            assert!(index_pending(&mut store, chain).unwrap());
            assert!(index_pending(&mut store, chain).unwrap());
            assert!(!index_pending(&mut store, chain).unwrap());
            let complete = read_page(&store, chain, MAX_PAGE_RECORDS, 0, None).unwrap();
            assert!(!complete.pending);
            assert!(complete.next_after.is_none());
            assert_eq!(complete.records.len(), expected_gaps.len());
            for (row, gap) in complete.records.iter().zip(expected_gaps) {
                assert_eq!(row.gap, gap);
                assert_eq!(row.reference, reference);
                assert_eq!(row.cursor, cursor);
            }
            let old = read_page(&store, chain, MAX_PAGE_RECORDS, 0, Some(&pin)).unwrap();
            assert_eq!(old.pin, Some(pin));
            assert_eq!(old.records.len(), MAX_CHUNK_GAPS);
        }
        std::fs::remove_dir_all(path).unwrap();
    }
}
