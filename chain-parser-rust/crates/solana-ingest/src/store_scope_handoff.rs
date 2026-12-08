use super::{journal_key, Store};
use crate::{
    rpc::FinalizedBankWitness,
    service::{
        scope_transition::{ScopeTransitionOrigin, ScopeTransitionProof},
        StreamEvidence,
    },
};
use rocksdb::{Direction, IteratorMode, WriteBatch};
use serde::{Deserialize, Serialize};
use xone_domain::{err, Record, Result, Snapshot, SnapshotRef};

const PREFIX: &str = "native-scope-handoff/";
const BASELINE_COMMIT: &str = "ONLINE_BASELINE_COMMIT";

fn handoff_key(sequence: u64) -> String {
    format!("{PREFIX}{sequence:020}")
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnerSource {
    source_id: String,
    session_id: String,
    bank_id: u64,
    wal_generation: u64,
    wal_cursor: u64,
    wal_record_sha256: String,
    manifest_sha256: String,
    catalog_identity: String,
    finalized_witness: FinalizedBankWitness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope_transition: Option<ScopeTransitionProof>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    snapshot_ref: SnapshotRef,
    owner_source: OwnerSource,
}

impl Observation {
    fn from_snapshot(snapshot_ref: SnapshotRef, source: StreamEvidence) -> Option<Self> {
        let witness = source.finalized_witness?;
        let block = &snapshot_ref.block;
        if source.kind != "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK"
            || !witness.matches_bank(
                block.number_or_slot,
                &block.hash,
                witness.parent_slot,
                &block.parent_hash,
            )
        {
            return None;
        }
        Some(Self {
            snapshot_ref,
            owner_source: OwnerSource {
                source_id: source.source_id,
                session_id: source.session_id,
                bank_id: source.bank_id,
                wal_generation: source.wal_generation,
                wal_cursor: source.wal_cursor,
                wal_record_sha256: source.wal_record_sha256,
                manifest_sha256: source.manifest_sha256,
                catalog_identity: source.catalog_identity,
                finalized_witness: witness,
                scope_transition: source.scope_transition,
            },
        })
    }
}

#[derive(Serialize)]
pub(crate) struct ScopeHandoff {
    observations: [Observation; 2],
    journal: [Record; 2],
}

fn is_pool_handoff(before: &SnapshotRef, after: &SnapshotRef) -> bool {
    before.block.chain_key == after.block.chain_key
        && before.block.number_or_slot < after.block.number_or_slot
        && before.scope_hash != after.scope_hash
        && before.online_generation < after.online_generation
        && before.journal_seq < after.journal_seq
        && before.writer_epoch == after.writer_epoch
        && before.canonical_epoch == after.canonical_epoch
        && before.schema_version == after.schema_version
        && before.owner_service == after.owner_service
        && before.owner_assignment_version == after.owner_assignment_version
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
    if proof.previous() != &previous.reference
        || !is_pool_handoff(&previous.reference, &next.reference)
        || proof.previous_manifest_sha256() != previous_source.manifest_sha256
        || proof.previous_native.as_ref() != Some(&ScopeTransitionOrigin::from(&previous_source))
        || previous_source.session_id == after.owner_source.session_id
        || store.baseline_record(&previous.reference)?.is_none()
    {
        return Ok(());
    }
    // The predecessor can itself be the result of an earlier scope handoff.
    previous_source.scope_transition = None;
    let Some(before) = Observation::from_snapshot(previous.reference, previous_source) else {
        return Ok(());
    };
    batch.put(
        handoff_key(next.reference.journal_seq),
        serde_json::to_vec(&[before, after]).map_err(|_| err("SCOPE_HANDOFF_ENCODING"))?,
    );
    Ok(())
}

impl Store {
    pub(crate) fn scope_handoff(&self, after: u64) -> Result<Option<ScopeHandoff>> {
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
            || !is_pool_handoff(&before.snapshot_ref, &after.snapshot_ref)
            || before.owner_source.scope_transition.is_some()
            || after
                .owner_source
                .scope_transition
                .as_ref()
                .map(ScopeTransitionProof::previous)
                != Some(&before.snapshot_ref)
        {
            return Err(err("SCOPE_HANDOFF_CORRUPT"));
        }
        let old = self
            .baseline_record(&before.snapshot_ref)?
            .ok_or_else(|| err("SCOPE_HANDOFF_JOURNAL_MISSING"))?;
        let new = self
            .baseline_record(&after.snapshot_ref)?
            .ok_or_else(|| err("SCOPE_HANDOFF_JOURNAL_MISSING"))?;
        Ok(Some(ScopeHandoff {
            observations,
            journal: [old, new],
        }))
    }

    fn baseline_record(&self, reference: &SnapshotRef) -> Result<Option<Record>> {
        let Some(bytes) = self
            .db
            .get(journal_key(reference.journal_seq))
            .map_err(|_| err("ROCKSDB_READ"))?
        else {
            return Ok(None);
        };
        let record: Record = serde_json::from_slice(&bytes).map_err(|_| err("JOURNAL_CORRUPT"))?;
        if &record.reference != reference || record.kind != BASELINE_COMMIT {
            return Ok(None);
        }
        Ok(Some(record))
    }
}
