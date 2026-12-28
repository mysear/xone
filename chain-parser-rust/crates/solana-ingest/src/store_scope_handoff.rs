use super::{journal_key, Store};
use crate::{
    committed_stream_source::{safe_id, valid_digest},
    rpc::FinalizedBankWitness,
    service::{
        scope_transition::{ScopeTransitionOrigin, ScopeTransitionProof},
        StreamEvidence,
    },
    stream::{BankAccountState, PROJECTION_SCHEMA_COMMIT},
};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use serde::{Deserialize, Serialize};
use xone_domain::{err, Record, Result, Snapshot, SnapshotRef};

const PREFIX: &str = "native-scope-handoff/";
const BASELINE_COMMIT: &str = "ONLINE_BASELINE_COMMIT";
const BLOCK_COMMIT: &str = "BLOCK_COMMIT";
const BANK_PAIR: &[u8] = b"native-bank-pair/v1";
const BANK_PAIR_WINDOW: u64 = 1024;

fn handoff_key(sequence: u64) -> String {
    format!("{PREFIX}{sequence:020}")
}

fn retained_bank_pair_key(sequence: u64) -> String {
    format!("native-bank-pair/retained/{}", sequence % BANK_PAIR_WINDOW)
}

// Only absent keys denote legacy lineage. An explicit null is corrupt.
fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnerSource {
    source_id: String,
    session_id: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    proto_commit: Option<String>,
    bank_id: u64,
    wal_generation: u64,
    wal_cursor: u64,
    wal_record_sha256: String,
    manifest_sha256: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    manifest_bytes: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    catalog_revision: Option<u64>,
    catalog_identity: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    bank_account_state: Option<BankAccountState>,
    finalized_witness: FinalizedBankWitness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope_transition: Option<ScopeTransitionProof>,
}

impl OwnerSource {
    fn legacy(&self) -> bool {
        self.proto_commit.is_none()
            && self.manifest_bytes.is_none()
            && self.catalog_revision.is_none()
            && self.bank_account_state.is_none()
    }

    fn valid_lineage(&self) -> bool {
        self.proto_commit.as_deref() == Some(PROJECTION_SCHEMA_COMMIT)
            && self.manifest_bytes.is_some_and(|bytes| bytes > 0)
            && self.catalog_revision.is_some_and(|revision| revision > 0)
            && self.bank_account_state.as_ref().is_some_and(|accounts| {
                valid_digest(&accounts.scope_sha256) && valid_digest(&accounts.state_sha256)
            })
    }

    fn consistent_with(&self, next: &Self) -> bool {
        // A discovered pool can change the effective catalog without changing
        // the operator revision. The effective catalog hash includes revision.
        (self.legacy() && next.legacy())
            || (self.valid_lineage()
                && next.valid_lineage()
                && self.catalog_revision <= next.catalog_revision
                && (self.catalog_identity != next.catalog_identity
                    || self.catalog_revision == next.catalog_revision))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    snapshot_ref: SnapshotRef,
    owner_source: OwnerSource,
}

impl Observation {
    fn witnessed(&self) -> bool {
        let block = &self.snapshot_ref.block;
        let source = &self.owner_source;
        let witness = &source.finalized_witness;
        safe_id(&source.source_id, true)
            && safe_id(&source.session_id, false)
            && source.wal_generation > 0
            && source.wal_cursor > 0
            && valid_digest(&source.wal_record_sha256)
            && valid_digest(&source.manifest_sha256)
            && valid_digest(&source.catalog_identity)
            && valid_digest(&witness.source_sha256)
            && witness.matches_bank(
                block.number_or_slot,
                &block.hash,
                witness.parent_slot,
                &block.parent_hash,
            )
    }

    fn from_snapshot(snapshot_ref: SnapshotRef, source: StreamEvidence) -> Option<Self> {
        let witness = source.finalized_witness?;
        if source.version != 1 || source.kind != "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK" {
            return None;
        }
        Some(Self {
            snapshot_ref,
            owner_source: OwnerSource {
                source_id: source.source_id,
                session_id: source.session_id,
                proto_commit: Some(source.proto_commit),
                bank_id: source.bank_id,
                wal_generation: source.wal_generation,
                wal_cursor: source.wal_cursor,
                wal_record_sha256: source.wal_record_sha256,
                manifest_sha256: source.manifest_sha256,
                manifest_bytes: Some(source.manifest_bytes),
                catalog_revision: Some(source.catalog_revision),
                catalog_identity: source.catalog_identity,
                bank_account_state: source.bank_account_state,
                finalized_witness: witness,
                scope_transition: source.scope_transition,
            },
        })
    }

    fn ordinary_bank(snapshot: &Snapshot) -> Option<Self> {
        let mut source = serde_json::from_str::<StreamEvidence>(&snapshot.source).ok()?;
        source.scope_transition = None;
        Self::from_snapshot(snapshot.reference.clone(), source)
    }
}

#[derive(Serialize)]
pub(crate) struct NativeCommitPair {
    observations: [Observation; 2],
    journal: [Record; 2],
}

fn same_native_scope(before: &SnapshotRef, after: &SnapshotRef) -> bool {
    before.block.chain_key == after.block.chain_key
        && before.scope_hash == after.scope_hash
        && before.adapter_set_hash == after.adapter_set_hash
        && before.schema_version == after.schema_version
        && before.canonical_epoch == after.canonical_epoch
        && before.owner_service == after.owner_service
        && before.owner_assignment_version == after.owner_assignment_version
}

fn consecutive_native_refs(before: &SnapshotRef, after: &SnapshotRef) -> bool {
    same_native_scope(before, after)
        && before.writer_epoch == after.writer_epoch
        && before.journal_seq.checked_add(1) == Some(after.journal_seq)
        && before.online_generation <= after.online_generation
        && before.block.number_or_slot < after.block.number_or_slot
        && before.block.hash == after.block.parent_hash
        && before.block.timestamp_ms <= after.block.timestamp_ms
}

fn native_commit_kind(kind: &str) -> bool {
    matches!(kind, BASELINE_COMMIT | BLOCK_COMMIT)
}

fn is_witnessed_native_pair(before: &Observation, after: &Observation) -> bool {
    consecutive_native_refs(&before.snapshot_ref, &after.snapshot_ref)
        && before.owner_source.consistent_with(&after.owner_source)
        && before.owner_source.catalog_identity == after.owner_source.catalog_identity
        && before.owner_source.scope_transition.is_none()
        && after.owner_source.scope_transition.is_none()
        && before.witnessed()
        && after.witnessed()
        && after.owner_source.finalized_witness.parent_slot
            == before.snapshot_ref.block.number_or_slot
}

pub(super) fn stage_native_bank_pair(
    store: &Store,
    next: &Snapshot,
    kind: &str,
    has_cursor: bool,
    batch: &mut WriteBatch,
) -> Result<()> {
    let Some(previous) = store.previous.as_ref() else {
        return Ok(());
    };
    if !native_commit_kind(kind) {
        // Rotation can revoke the current scope before the pair is sealed. Keep
        // the original receipt for a subsequent baseline in the same scope.
        // Reads never expose it while the latest journal record is a revocation.
        return Ok(());
    }
    if !has_cursor
        || !same_native_scope(previous, &next.reference)
        || previous.writer_epoch != next.reference.writer_epoch
    {
        batch.delete(BANK_PAIR);
        return Ok(());
    }
    if !consecutive_native_refs(previous, &next.reference) {
        return Ok(());
    }
    let Some(current) = store
        .current
        .as_ref()
        .filter(|state| &state.reference == previous)
    else {
        return Ok(());
    };
    let (Some(before), Some(after)) = (
        Observation::ordinary_bank(current),
        Observation::ordinary_bank(next),
    ) else {
        return Ok(());
    };
    if is_witnessed_native_pair(&before, &after) {
        let raw =
            serde_json::to_vec(&[before, after]).map_err(|_| err("NATIVE_BANK_PAIR_ENCODING"))?;
        batch.put(BANK_PAIR, &raw);
        batch.put(retained_bank_pair_key(next.reference.journal_seq), raw);
    }
    Ok(())
}

fn is_pool_handoff(before: &SnapshotRef, after: &SnapshotRef) -> bool {
    before.block.chain_key == after.block.chain_key
        && before.block.number_or_slot < after.block.number_or_slot
        && before.block.timestamp_ms <= after.block.timestamp_ms
        && before.scope_hash != after.scope_hash
        && before.online_generation < after.online_generation
        && before.journal_seq < after.journal_seq
        && before.writer_epoch == after.writer_epoch
        && before.canonical_epoch == after.canonical_epoch
        && before.schema_version == after.schema_version
        && before.owner_service == after.owner_service
        && before.owner_assignment_version == after.owner_assignment_version
}

fn is_witnessed_handoff(before: &Observation, after: &Observation) -> bool {
    let old = &before.owner_source;
    let new = &after.owner_source;
    let Some(proof) = &new.scope_transition else {
        return false;
    };
    let Some(origin) = &proof.previous_native else {
        return false;
    };
    is_pool_handoff(&before.snapshot_ref, &after.snapshot_ref)
        && old.consistent_with(new)
        && old.scope_transition.is_none()
        && before.witnessed()
        && after.witnessed()
        && proof.previous() == &before.snapshot_ref
        && old.session_id != new.session_id
        && old.source_id == origin.source_id
        && old.session_id == origin.session_id
        && old.bank_id == origin.bank_id
        && old.wal_generation == origin.wal_generation
        && old.wal_cursor == origin.wal_cursor
        && old.wal_record_sha256 == origin.wal_record_sha256
        && old.manifest_sha256 == proof.previous_manifest_sha256()
        && old.catalog_identity == origin.catalog_identity
        && (old.legacy()
            || (old.catalog_revision == Some(origin.catalog_revision)
                && old.bank_account_state.as_ref() == Some(proof.previous_accounts())))
        && proof.matches_publication(
            &new.source_id,
            &new.session_id,
            new.bank_id,
            &new.manifest_sha256,
            new.bank_account_state.as_ref(),
            &new.finalized_witness,
        )
}

pub(super) fn stage(
    store: &Store,
    next: &Snapshot,
    kind: &str,
    batch: &mut WriteBatch,
) -> Result<()> {
    if kind != BASELINE_COMMIT
        || !store
            .previous
            .as_ref()
            .is_some_and(|previous| is_pool_handoff(previous, &next.reference))
    {
        return Ok(());
    }
    let Ok(next_source) = serde_json::from_str::<StreamEvidence>(&next.source) else {
        return Ok(());
    };
    let Some(after) = Observation::from_snapshot(next.reference.clone(), next_source) else {
        return Ok(());
    };
    let Some(proof) = after.owner_source.scope_transition.as_ref() else {
        return Ok(());
    };
    let Some(previous) = store.persisted_snapshot()? else {
        return Ok(());
    };
    let Ok(mut previous_source) = serde_json::from_str::<StreamEvidence>(&previous.source) else {
        return Ok(());
    };
    // Manifest pool IDs are retained only in the proof, not OwnerSource.
    if proof.previous_native.as_ref() != Some(&ScopeTransitionOrigin::from(&previous_source)) {
        return Ok(());
    }
    // The predecessor can itself be the result of an earlier scope handoff.
    previous_source.scope_transition = None;
    let Some(before) = Observation::from_snapshot(previous.reference, previous_source) else {
        return Ok(());
    };
    if !is_witnessed_handoff(&before, &after)
        || store.baseline_record(&before.snapshot_ref)?.is_none()
    {
        return Ok(());
    }
    batch.put(
        handoff_key(next.reference.journal_seq),
        serde_json::to_vec(&[before, after]).map_err(|_| err("SCOPE_HANDOFF_ENCODING"))?,
    );
    Ok(())
}

impl Store {
    pub(crate) fn native_bank_pair(
        &self,
        writer_epoch: Option<u64>,
        ending: Option<u64>,
    ) -> Result<Option<NativeCommitPair>> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let Some(latest) = self.previous.as_ref().filter(|reference| {
            reference.owner_service == self.owner
                && reference.owner_assignment_version == self.assignment
                && writer_epoch.is_none_or(|epoch| reference.writer_epoch == epoch)
        }) else {
            return Ok(None);
        };
        let retained = if let Some(sequence) = ending {
            if sequence < 2
                || latest
                    .journal_seq
                    .checked_sub(sequence)
                    .is_none_or(|age| age >= BANK_PAIR_WINDOW)
            {
                return Ok(None);
            }
            self.db
                .get(retained_bank_pair_key(sequence))
                .map_err(|_| err("ROCKSDB_READ"))?
        } else {
            None
        };
        let raw = match retained {
            Some(raw) => raw,
            // Old stores have only the latest pair. It qualifies below when its sequence matches.
            None => match self.db.get(BANK_PAIR).map_err(|_| err("ROCKSDB_READ"))? {
                Some(raw) => raw,
                None => return Ok(None),
            },
        };
        let observations: [Observation; 2] =
            serde_json::from_slice(&raw).map_err(|_| err("NATIVE_BANK_PAIR_CORRUPT"))?;
        let [before, after] = &observations;
        if !is_witnessed_native_pair(before, after) {
            return Err(err("NATIVE_BANK_PAIR_CORRUPT"));
        }
        let end = &after.snapshot_ref;
        // A live owner can supply exact evidence from before a same-scope
        // source cutover. The latest endpoint must still reflect its own epoch.
        if ending.is_some_and(|sequence| sequence != end.journal_seq)
            || !same_native_scope(end, latest)
            || end.writer_epoch > latest.writer_epoch
            || (ending.is_none() && end.writer_epoch != latest.writer_epoch)
            || latest.journal_seq < end.journal_seq
            || latest.online_generation < end.online_generation
            || latest.block.number_or_slot < end.block.number_or_slot
            || (latest.block.number_or_slot == end.block.number_or_slot
                && latest.block != end.block)
            || (latest.journal_seq == end.journal_seq && latest != end)
        {
            return Ok(None);
        }
        if latest != end && self.publication_record(latest)?.is_none() {
            return Ok(None);
        }
        let journal = match self
            .publication_records(&observations, "NATIVE_BANK_PAIR_JOURNAL_MISSING")
        {
            Ok(records) => records,
            Err(error) if error.0 == "NATIVE_BANK_PAIR_JOURNAL_MISSING" => {
                let first_retained = self
                    .db
                    .iterator(IteratorMode::From(b"journal/", Direction::Forward))
                    .next()
                    .transpose()
                    .map_err(|_| err("ROCKSDB_READ"))?;
                if first_retained.is_some_and(|(key, _)| {
                    key.starts_with(b"journal/")
                        && key.as_ref() > journal_key(before.snapshot_ref.journal_seq).as_bytes()
                }) {
                    return Ok(None);
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        Ok(Some(NativeCommitPair {
            observations,
            journal,
        }))
    }

    pub(crate) fn scope_handoff(&self, after: u64) -> Result<Option<NativeCommitPair>> {
        if self.uncertain {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let Some(next) = after.checked_add(1) else {
            return Ok(None);
        };
        let start = handoff_key(next);
        let Some(entry) = self
            .db
            .iterator(IteratorMode::From(start.as_bytes(), Direction::Forward))
            .next()
        else {
            return Ok(None);
        };
        let (key, value) = entry.map_err(|_| err("ROCKSDB_READ"))?;
        if !key.starts_with(PREFIX.as_bytes()) {
            return Ok(None);
        }
        let observations: [Observation; 2] =
            serde_json::from_slice(&value).map_err(|_| err("SCOPE_HANDOFF_CORRUPT"))?;
        let [before, after] = &observations;
        if key.as_ref() != handoff_key(after.snapshot_ref.journal_seq).as_bytes()
            || !is_witnessed_handoff(before, after)
        {
            return Err(err("SCOPE_HANDOFF_CORRUPT"));
        }
        let journal = self.publication_records(&observations, "SCOPE_HANDOFF_JOURNAL_MISSING")?;
        Ok(Some(NativeCommitPair {
            observations,
            journal,
        }))
    }

    fn publication_records(
        &self,
        observations: &[Observation; 2],
        missing: &str,
    ) -> Result<[Record; 2]> {
        let [before, after] = observations;
        Ok([
            self.publication_record(&before.snapshot_ref)?
                .ok_or_else(|| err(missing))?,
            self.publication_record(&after.snapshot_ref)?
                .ok_or_else(|| err(missing))?,
        ])
    }

    fn publication_record(&self, reference: &SnapshotRef) -> Result<Option<Record>> {
        let Some(bytes) = self
            .db
            .get(journal_key(reference.journal_seq))
            .map_err(|_| err("ROCKSDB_READ"))?
        else {
            return Ok(None);
        };
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| err("JOURNAL_CORRUPT"))?;
        if &record.reference != reference || !native_commit_kind(&record.kind) {
            return Ok(None);
        }
        if record.record_id
            != format!(
                "{}/{}/{}",
                reference.block.chain_key, reference.online_generation, reference.journal_seq
            )
            || record.validate_payload().is_err()
            || xone_domain::scope_hash(&record.pools)? != reference.scope_hash
        {
            return Err(err("JOURNAL_CORRUPT"));
        }
        Ok(Some(record))
    }

    fn baseline_record(&self, reference: &SnapshotRef) -> Result<Option<Record>> {
        let record = self.publication_record(reference)?;
        Ok(record.filter(|record| record.kind == BASELINE_COMMIT))
    }
}

#[test]
fn native_bank_pair_survives_a_later_commit_and_reopen_but_hides_during_revocation() {
    use xone_kafka_transport::{Cursor, Unit};

    let base = crate::owner_baseline::snapshot(xone_observability::now_ms());
    let path = std::env::temp_dir().join(format!("native-bank-pair-{}", std::process::id()));
    let mut store = Store::open(
        &path,
        &base.reference.owner_service,
        base.reference.owner_assignment_version,
    )
    .unwrap();
    let bank = |slot: u8, sequence: u64| {
        let mut snapshot = base.clone();
        snapshot.reference.block.number_or_slot = u64::from(slot);
        snapshot.reference.block.hash = bs58::encode([slot; 32]).into_string();
        snapshot.reference.block.parent_hash = bs58::encode([slot - 1; 32]).into_string();
        for pool in &mut snapshot.pools {
            if let Some(cpmm) = &mut pool.raydium_cpmm {
                cpmm.bank_slot = u64::from(slot);
            }
        }
        snapshot.reference.journal_seq = sequence;
        snapshot.reference.online_generation = sequence;
        snapshot.source = serde_json::json!({
            "version": 1, "kind": "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK",
            "source_id": "native-source", "session_id": "native-session", "proto_commit": PROJECTION_SCHEMA_COMMIT,
            "bank_id": slot, "wal_generation": 1, "wal_cursor": sequence,
            "wal_record_sha256": "a".repeat(64), "manifest_sha256": "b".repeat(64), "manifest_bytes": slot,
            "catalog_revision": 1, "catalog_identity": "c".repeat(64),
            "bank_account_state": {
                "scope_sha256": "e".repeat(64), "state_sha256": format!("{slot:064x}"),
            },
            "finalized_witness": {
                "source_sha256": "d".repeat(64), "slot": slot,
                "blockhash": snapshot.reference.block.hash, "parent_slot": slot - 1,
                "previous_blockhash": snapshot.reference.block.parent_hash,
            },
        })
        .to_string();
        snapshot
    };
    let apply = |store: &mut Store, snapshot: &Snapshot| {
        store
            .prepare(&Unit {
                kind: BASELINE_COMMIT.into(),
                snapshot: snapshot.clone(),
                normalized_facts: None,
            })
            .unwrap();
        store
            .apply_prepared(Cursor {
                topic: "local-owner/solana:localnet".into(),
                partition: 0,
                offset: i64::try_from(snapshot.reference.journal_seq).unwrap(),
            })
            .unwrap();
    };
    let first = bank(100, 1);
    let second = bank(101, 2);
    let later = bank(104, 3);
    let mut incomplete = later.clone();
    let mut source: serde_json::Value = serde_json::from_str(&incomplete.source).unwrap();
    source.as_object_mut().unwrap().remove("bank_account_state");
    incomplete.source = source.to_string();
    let observation = Observation::ordinary_bank(&incomplete).unwrap();
    assert!(observation.owner_source.bank_account_state.is_none());
    let incomplete = serde_json::to_value(observation).unwrap();
    assert!(incomplete["owner_source"]
        .get("bank_account_state")
        .is_none());

    apply(&mut store, &first);
    assert!(store.native_bank_pair(None, None).unwrap().is_none());
    apply(&mut store, &second);
    apply(&mut store, &later);
    store.reopen().unwrap();
    assert!(store.current().is_none());
    let pair = store
        .native_bank_pair(Some(first.reference.writer_epoch), None)
        .unwrap()
        .unwrap();
    assert_eq!(pair.observations[0].snapshot_ref, first.reference);
    assert_eq!(pair.observations[1].snapshot_ref, second.reference);
    assert_eq!(pair.journal[0].pools, first.pools);
    assert_eq!(pair.journal[1].pools, second.pools);
    let lineage_fields = [
        "proto_commit",
        "manifest_bytes",
        "catalog_revision",
        "bank_account_state",
    ];
    for (observation, snapshot) in pair.observations.iter().zip([&first, &second]) {
        let projected = serde_json::to_value(&observation.owner_source).unwrap();
        let committed: serde_json::Value = serde_json::from_str(&snapshot.source).unwrap();
        for field in lineage_fields {
            assert_eq!(projected[field], committed[field], "{field}");
        }
    }

    let mut legacy = serde_json::to_value(&pair.observations).unwrap();
    for index in 0..2 {
        let mut partial = legacy.clone();
        partial[index]["owner_source"]
            .as_object_mut()
            .unwrap()
            .remove("manifest_bytes");
        store
            .db
            .put(BANK_PAIR, serde_json::to_vec(&partial).unwrap())
            .unwrap();
        store.reopen().unwrap();
        assert_eq!(
            store.native_bank_pair(None, None).err().unwrap().0,
            "NATIVE_BANK_PAIR_CORRUPT"
        );
    }
    for row in legacy.as_array_mut().unwrap() {
        let source = row["owner_source"].as_object_mut().unwrap();
        for field in lineage_fields {
            assert!(source.remove(field).is_some(), "{field}");
        }
    }
    store
        .db
        .put(BANK_PAIR, serde_json::to_vec(&legacy).unwrap())
        .unwrap();
    let second_key = retained_bank_pair_key(2);
    store.db.delete(&second_key).unwrap();
    store.reopen().unwrap();
    let retained = store.native_bank_pair(None, Some(2)).unwrap().unwrap();
    assert_eq!(serde_json::to_value(retained.observations).unwrap(), legacy);
    assert!(store.native_bank_pair(None, Some(3)).unwrap().is_none());
    assert!(store
        .native_bank_pair(Some(first.reference.writer_epoch + 1), Some(2))
        .unwrap()
        .is_none());
    store
        .db
        .put(&second_key, serde_json::to_vec(&pair.observations).unwrap())
        .unwrap();

    store.revoke_local(later).unwrap();
    assert!(store.native_bank_pair(None, None).unwrap().is_none());
    assert!(store.native_bank_pair(None, Some(2)).unwrap().is_none());
    let resumed = bank(106, 5);
    apply(&mut store, &resumed);
    assert_eq!(
        store.native_bank_pair(None, None).unwrap().unwrap().journal[1].reference,
        second.reference
    );
    let advanced = bank(107, 6);
    apply(&mut store, &advanced);
    store.reopen().unwrap();
    let latest_pair = store.native_bank_pair(None, None).unwrap().unwrap();
    assert_eq!(latest_pair.journal[1].reference, advanced.reference);
    let selected = store.native_bank_pair(None, Some(2)).unwrap().unwrap();
    assert_eq!(selected.journal[0].reference, first.reference);
    assert_eq!(selected.journal[1].reference, second.reference);
    for missing in [0, 1, 3, 5, 7] {
        assert!(store
            .native_bank_pair(None, Some(missing))
            .unwrap()
            .is_none());
    }

    // The circular key is only a locator. It cannot stand in for the sequence in a receipt.
    store
        .db
        .put(
            &second_key,
            serde_json::to_vec(&latest_pair.observations).unwrap(),
        )
        .unwrap();
    assert!(store.native_bank_pair(None, Some(2)).unwrap().is_none());
    store
        .db
        .put(
            &second_key,
            serde_json::to_vec(&selected.observations).unwrap(),
        )
        .unwrap();

    store.db.delete(journal_key(2)).unwrap();
    assert_eq!(
        store.native_bank_pair(None, Some(2)).err().unwrap().0,
        "NATIVE_BANK_PAIR_JOURNAL_MISSING"
    );
    store.db.delete(journal_key(1)).unwrap();
    assert!(store.native_bank_pair(None, Some(2)).unwrap().is_none());

    for record in &selected.journal {
        store
            .db
            .put(
                journal_key(record.reference.journal_seq),
                serde_json::to_vec(record).unwrap(),
            )
            .unwrap();
    }
    // A gap can leave a circular slot untouched even when its sequence ages out.
    apply(&mut store, &bank(109, 1 + BANK_PAIR_WINDOW));
    assert!(store.native_bank_pair(None, Some(2)).unwrap().is_some());
    apply(&mut store, &bank(111, 2 + BANK_PAIR_WINDOW));
    assert!(store.native_bank_pair(None, Some(2)).unwrap().is_none());
    assert!(store.native_bank_pair(None, None).unwrap().is_some());

    let old_epoch = first.reference.writer_epoch;
    let new_epoch = Some(old_epoch + 1);
    let bank_after_cutover = |slot, sequence| {
        let mut next_owner = bank(slot, sequence);
        next_owner.reference.writer_epoch = old_epoch + 1;
        next_owner
    };
    apply(&mut store, &bank_after_cutover(112, 3 + BANK_PAIR_WINDOW));
    let archived = store.native_bank_pair(new_epoch, Some(6)).unwrap().unwrap();
    assert_eq!(archived.journal[1].reference.writer_epoch, old_epoch);
    assert!(store
        .native_bank_pair(Some(old_epoch), Some(6))
        .unwrap()
        .is_none());
    assert!(store.native_bank_pair(new_epoch, None).unwrap().is_none());
    let latest_owner_bank = bank_after_cutover(113, 4 + BANK_PAIR_WINDOW);
    apply(&mut store, &latest_owner_bank);
    assert!(store
        .native_bank_pair(new_epoch, Some(4 + BANK_PAIR_WINDOW))
        .unwrap()
        .is_some());
    assert!(store
        .native_bank_pair(new_epoch, Some(6))
        .unwrap()
        .is_some());
    store.revoke_local(latest_owner_bank).unwrap();
    assert!(store
        .native_bank_pair(new_epoch, Some(6))
        .unwrap()
        .is_none());
    drop(store);
    std::fs::remove_dir_all(path).unwrap();
}
