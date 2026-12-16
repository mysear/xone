//! Verify the native lineage carried by a pinned committed journal unit.
//! The caller independently attests Kafka placement and the actual Bank archive.

use crate::{
    bank_manifest::read_bounded_bytes,
    rpc::FinalizedBankWitness,
    service::StreamEvidence,
    stream::{BankAccountState, PROJECTION_SCHEMA_COMMIT},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use xone_domain::{err, hash, Result, SnapshotRef};
use xone_kafka_transport::{checkpoint::MAX_BYTES, decode_unit, encode_unit};

const SOURCE_KIND: &str = "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK";

#[derive(Serialize)]
struct SourceProjection {
    source_id: String,
    session_id: String,
    proto_commit: String,
    bank_id: u64,
    wal_generation: u64,
    wal_cursor: u64,
    wal_record_sha256: String,
    manifest_sha256: String,
    manifest_bytes: u64,
    catalog_revision: u64,
    catalog_identity: String,
    bank_account_state: BankAccountState,
    finalized_witness: Option<FinalizedBankWitness>,
}

#[derive(Serialize)]
struct Report<'a> {
    version: u32,
    scope: &'static str,
    reference: SnapshotRef,
    unit_sha256: &'a str,
    unit_kind: String,
    pool_state_sha256: String,
    source: SourceProjection,
}

pub(crate) fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value.bytes().any(|b| b != b'0')
}

pub(crate) fn safe_id(value: &str, underscore: bool) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || underscore && b == b'_')
}

pub fn verify_committed_stream_source(path: &Path, pin: &str) -> Result<String> {
    if !valid_digest(pin) {
        return Err(err("STREAM_COMMITTED_UNIT_PIN"));
    }
    let meta = fs::symlink_metadata(path).map_err(|_| err("STREAM_COMMITTED_UNIT_FILE"))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_BYTES as u64 {
        return Err(err("STREAM_COMMITTED_UNIT_FILE"));
    }
    let raw = read_bounded_bytes(path, MAX_BYTES).map_err(|_| err("STREAM_COMMITTED_UNIT_FILE"))?;
    let report = verify_unit(&raw, pin)?;
    serde_json::to_string(&report).map_err(|_| err("STREAM_COMMITTED_UNIT_REPORT"))
}

fn verify_unit<'a>(raw: &[u8], pin: &'a str) -> Result<Report<'a>> {
    if hex::encode(Sha256::digest(raw)) != pin {
        return Err(err("STREAM_COMMITTED_UNIT_CHECKSUM"));
    }
    let unit = decode_unit(raw)?;
    if encode_unit(&unit)? != raw {
        return Err(err("STREAM_COMMITTED_UNIT_NONCANONICAL"));
    }
    if !matches!(
        unit.kind.as_str(),
        "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT" | "REORG_COMMIT"
    ) {
        return Err(err("STREAM_COMMITTED_UNIT_KIND"));
    }
    let reference = unit.snapshot.reference;
    let block = &reference.block;
    if !block.chain_key.starts_with("solana:")
        || block.chain_key.len() > 128
        || reference.owner_service != "chain-parser-rust"
        || reference.owner_assignment_version == 0
        || block.number_or_slot == 0
        || block.hash == block.parent_hash
    {
        return Err(err("STREAM_COMMITTED_UNIT_IDENTITY"));
    }
    let source: StreamEvidence = serde_json::from_str(&unit.snapshot.source)
        .map_err(|_| err("STREAM_COMMITTED_SOURCE_SCHEMA"))?;
    if source.version != 1
        || source.kind != SOURCE_KIND
        || source.proto_commit != PROJECTION_SCHEMA_COMMIT
        || !safe_id(&source.source_id, true)
        || !safe_id(&source.session_id, false)
        || source.wal_generation == 0
        || source.wal_cursor == 0
        || source.manifest_bytes == 0
        || source.catalog_revision == 0
        || !valid_digest(&source.wal_record_sha256)
        || !valid_digest(&source.manifest_sha256)
        || !valid_digest(&source.catalog_identity)
    {
        return Err(err("STREAM_COMMITTED_SOURCE_IDENTITY"));
    }
    let bank_accounts = source
        .bank_account_state
        .filter(|accounts| {
            valid_digest(&accounts.scope_sha256) && valid_digest(&accounts.state_sha256)
        })
        .ok_or_else(|| err("STREAM_COMMITTED_SOURCE_ACCOUNTS"))?;
    if source.finalized_witness.as_ref().is_some_and(|witness| {
        !valid_digest(&witness.source_sha256)
            || !witness.matches_bank(
                block.number_or_slot,
                &block.hash,
                witness.parent_slot,
                &block.parent_hash,
            )
    }) {
        return Err(err("STREAM_COMMITTED_SOURCE_FINALITY"));
    }
    let mut pools = unit.snapshot.pools;
    pools.sort_unstable_by(|left, right| left.pool_id.cmp(&right.pool_id));
    Ok(Report {
        version: 1,
        scope: "SOLANA_COMMITTED_STREAM_SOURCE",
        reference,
        unit_sha256: pin,
        unit_kind: unit.kind,
        pool_state_sha256: hash(&pools)?,
        source: SourceProjection {
            source_id: source.source_id,
            session_id: source.session_id,
            proto_commit: source.proto_commit,
            bank_id: source.bank_id,
            wal_generation: source.wal_generation,
            wal_cursor: source.wal_cursor,
            wal_record_sha256: source.wal_record_sha256,
            manifest_sha256: source.manifest_sha256,
            manifest_bytes: source.manifest_bytes,
            catalog_revision: source.catalog_revision,
            catalog_identity: source.catalog_identity,
            bank_account_state: bank_accounts,
            finalized_witness: source.finalized_witness,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use xone_domain::{scope_hash, BlockRef, Pool, Snapshot, SCHEMA_VERSION};
    use xone_kafka_transport::Unit;

    fn fixture() -> (Unit, StreamEvidence) {
        let chain = "solana:mainnet-beta";
        let pool = |id| {
            serde_json::from_value::<Pool>(json!({
                "chain_key": chain, "pool_id": id, "protocol": "fixture-cpmm",
                "token0": "A", "token1": "B", "reserve0": "1000", "reserve1": "2000",
                "fee_numerator": 3, "fee_denominator": 1000, "adapter_version": "fixture/1",
                "token_behavior": "standard",
            }))
            .unwrap()
        };
        let pools = vec![pool("pool-b"), pool("pool-a")];
        let block = BlockRef {
            chain_key: chain.into(),
            number_or_slot: 42,
            hash: bs58::encode([1; 32]).into_string(),
            parent_hash: bs58::encode([2; 32]).into_string(),
            timestamp_ms: 42_000,
        };
        let source = StreamEvidence {
            version: 1,
            kind: SOURCE_KIND.into(),
            source_id: "native_primary".into(),
            session_id: "wal-01-02-03".into(),
            proto_commit: PROJECTION_SCHEMA_COMMIT.into(),
            bank_id: 8,
            wal_generation: 3,
            wal_cursor: 19,
            wal_record_sha256: "1".repeat(64),
            manifest_sha256: "2".repeat(64),
            manifest_bytes: 2048,
            manifest_pool_ids: vec!["pool-a".into(), "pool-b".into()],
            intermediate_manifests: vec![],
            bank_account_state: Some(BankAccountState {
                scope_sha256: "5".repeat(64),
                state_sha256: "6".repeat(64),
            }),
            finalized_witness: Some(FinalizedBankWitness {
                source_sha256: "7".repeat(64),
                slot: block.number_or_slot,
                blockhash: block.hash.clone(),
                parent_slot: 40,
                previous_blockhash: block.parent_hash.clone(),
            }),
            catalog_revision: 1,
            catalog_identity: "3".repeat(64),
            operator_catalog_identity: Some("4".repeat(64)),
            scope_transition: None,
        };
        let unit = Unit {
            kind: "ONLINE_BASELINE_COMMIT".into(),
            normalized_facts: None,
            snapshot: Snapshot {
                reference: SnapshotRef {
                    block,
                    canonical_epoch: 1,
                    journal_seq: 4,
                    schema_version: SCHEMA_VERSION,
                    adapter_set_hash: "a".repeat(64),
                    online_generation: 3,
                    scope_hash: scope_hash(&pools).unwrap(),
                    writer_epoch: 2,
                    owner_service: "chain-parser-rust".into(),
                    owner_assignment_version: 1,
                },
                pools,
                source: String::new(),
                history_gaps: vec![],
                history_gap_archive: None,
            },
        };
        (unit, source)
    }

    fn committed_bytes(unit: &mut Unit, source: &StreamEvidence) -> Vec<u8> {
        unit.snapshot.source = serde_json::to_string(source).unwrap();
        encode_unit(unit).unwrap()
    }

    fn digest(raw: &[u8]) -> String {
        hex::encode(Sha256::digest(raw))
    }

    fn assert_reject(raw: &[u8], pin: &str, expected: &str) {
        assert!(matches!(verify_unit(raw, pin), Err(error) if error.0 == expected));
    }

    #[test]
    fn reports_projected_bank_lineage_and_hashes_the_sorted_typed_state() {
        let (mut unit, mut source) = fixture();
        let raw = committed_bytes(&mut unit, &source);
        let pin = digest(&raw);
        let report = verify_unit(&raw, &pin).unwrap();
        let result = serde_json::to_value(report).unwrap();
        let sorted = [&unit.snapshot.pools[1], &unit.snapshot.pools[0]];
        assert_eq!(result["reference"], json!(unit.snapshot.reference));
        assert_eq!(result["unit_sha256"], pin);
        assert_eq!(result["source"]["source_id"], "native_primary");
        assert_eq!(result["source"]["wal_cursor"], 19);
        assert_eq!(result["source"]["finalized_witness"]["parent_slot"], 40);
        assert_eq!(result["pool_state_sha256"], hash(&sorted).unwrap());
        assert!(result["source"].get("operator_catalog_identity").is_none());
        assert!(result["source"].get("manifest_pool_ids").is_none());
        source.finalized_witness = None;
        let raw = committed_bytes(&mut unit, &source);
        let legacy: Value =
            serde_json::to_value(verify_unit(&raw, &digest(&raw)).unwrap()).unwrap();
        assert!(legacy["source"]["finalized_witness"].is_null());
    }

    #[test]
    fn rejects_wrong_pin_noncanonical_unit_and_nonserving_kind() {
        let (mut unit, source) = fixture();
        let mut raw = committed_bytes(&mut unit, &source);
        assert_reject(&raw, &"9".repeat(64), "STREAM_COMMITTED_UNIT_CHECKSUM");
        raw.extend([0xf8, 0x07, 0x01]); // Valid unknown protobuf field.
        assert_reject(&raw, &digest(&raw), "STREAM_COMMITTED_UNIT_NONCANONICAL");
        unit.kind = "ONLINE_SCOPE_REVOKED".into();
        let raw = committed_bytes(&mut unit, &source);
        assert_reject(&raw, &digest(&raw), "STREAM_COMMITTED_UNIT_KIND");
    }

    #[test]
    fn rejects_bad_owner_witness_link_and_secret_bearing_source_id() {
        let (mut unit, mut source) = fixture();
        unit.snapshot.reference.owner_service = "chain-parser-go".into();
        let raw = committed_bytes(&mut unit, &source);
        assert_reject(&raw, &digest(&raw), "STREAM_COMMITTED_UNIT_IDENTITY");
        unit.snapshot.reference.owner_service = "chain-parser-rust".into();
        source.finalized_witness.as_mut().unwrap().slot += 1;
        let raw = committed_bytes(&mut unit, &source);
        assert_reject(&raw, &digest(&raw), "STREAM_COMMITTED_SOURCE_FINALITY");
        source.source_id = "https://credential.invalid/private".into();
        let raw = committed_bytes(&mut unit, &source);
        assert_reject(&raw, &digest(&raw), "STREAM_COMMITTED_SOURCE_IDENTITY");
    }
}
