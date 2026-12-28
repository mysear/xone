use super::*;
use xone_domain::{Gap, HistoryGapArchiveRef, Snapshot};
use xone_kafka_transport::{encode, Assembler};
use xone_state_replica::Replica;

const CHAIN: &str = "solana:localnet";

fn checkpoint() -> Bootstrap {
    let mut snapshot: Snapshot = serde_json::from_str(include_str!(
        "../../../../test/fixtures/solana/baseline.json"
    ))
    .unwrap();
    snapshot.reference.block.timestamp_ms = 1_700_000_000_000;
    snapshot.history_gap_archive = Some(HistoryGapArchiveRef {
        through: 128,
        sha256: "a".repeat(64),
    });
    snapshot.history_gaps.push(Gap {
        from: 799_990,
        to: 799_999,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    });
    Bootstrap {
        snapshot,
        cursor: Cursor {
            topic: "test.solana-replay".into(),
            partition: 0,
            offset: 100,
        },
    }
}

fn replica(boot: &Bootstrap) -> Replica {
    let replica = Replica::new(vec![(CHAIN.into(), "chain-parser-rust".into(), 1)]);
    replica
        .restore_owner_checkpoint(boot.snapshot.clone())
        .unwrap();
    replica
}

fn child(parent: &Snapshot, hash: &str) -> Unit {
    let mut snapshot = parent.clone();
    let r = &mut snapshot.reference;
    r.journal_seq += 1;
    r.block.number_or_slot += 3;
    r.block.timestamp_ms += 1_200;
    r.block.parent_hash = std::mem::replace(&mut r.block.hash, hash.into());
    snapshot.source = format!("bank-{}", r.journal_seq);
    snapshot.pools[0].reserve0 = r.block.number_or_slot.to_string().parse().unwrap();
    Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot,
        normalized_facts: None,
    }
}

#[test]
fn solana_checkpoint_tail_matches_direct_application() {
    let base = checkpoint();
    let (manifest, raw, payload) = checkpoint::local::encode(&base, checkpoint::MAX_BYTES).unwrap();
    let pin = hex::encode(Sha256::digest(&raw));
    let downloaded = checkpoint::decode(&raw, &payload, &pin, checkpoint::MAX_BYTES).unwrap();
    let first = child(&base.snapshot, "11111111111111111111111111111115");
    let second = child(&first.snapshot, "11111111111111111111111111111116");
    let target = second.snapshot.clone();
    let direct = replica(&base);
    let mut frames = Vec::new();
    for unit in [first, second] {
        frames.extend(encode(&unit, 1024).unwrap());
        super::super::apply_kafka_unit(&direct, CHAIN, unit).unwrap();
    }
    let expected = direct.quote_view(CHAIN).unwrap();
    for version in [1, 2] {
        let catalog = RecoveryCatalog {
            schema_version: version,
            checkpoint: Catalog {
                manifest_url: String::new(),
                manifest_sha256: pin.clone(),
                manifest: manifest.clone(),
            },
            head_reference: target.reference.clone(),
            head_cursor: checkpoint::ManifestCursor {
                topic: base.cursor.topic.clone(),
                partition: base.cursor.partition,
                next_offset: (base.cursor.offset + frames.len() as i64).to_string(),
            },
        };
        let end = recovery_target(&catalog, checkpoint::MAX_BYTES, frames.len()).unwrap();
        let mut cursor = downloaded.cursor.clone();
        let staged = replica(&downloaded);
        let mut assembler = Assembler::new(checkpoint::MAX_BYTES);
        let mut replayed = None;
        for frame in &frames {
            cursor.offset += 1;
            if let Some(unit) = assembler.push(frame.clone()).unwrap() {
                replayed = replay_unit(
                    &staged,
                    unit,
                    cursor.clone(),
                    &end,
                    &catalog.head_reference,
                    version,
                )
                .unwrap();
                assert_eq!(replayed.is_some(), cursor == end);
            }
        }
        assert!(!assembler.in_progress());
        let replayed = replayed.unwrap();
        assert_eq!(replayed.cursor, end);
        assert_eq!(replayed.snapshot, target);
        let actual = staged.quote_view(CHAIN).unwrap();
        assert_eq!(actual.reference, expected.reference);
        assert_eq!(actual.source, expected.source);
        assert_eq!(actual.history_gaps, expected.history_gaps);
        assert_eq!(actual.history_gap_archive, expected.history_gap_archive);
        assert_eq!(actual.pools, expected.pools);
        assert_eq!(actual.view_id, expected.view_id);
        assert_eq!(actual.graph_version, expected.graph_version);
    }
}

#[test]
fn solana_checkpoint_tail_rejects_invalid_bank_after_valid_prefix() {
    let base = checkpoint();
    let first = child(&base.snapshot, "11111111111111111111111111111115");
    let second = child(&first.snapshot, "11111111111111111111111111111116");
    let mut position = base.cursor.clone();
    position.offset += 3;
    let mut target = position.clone();
    target.offset += 3;
    let staged = replica(&base);
    assert!(replay_unit(
        &staged,
        first,
        position,
        &target,
        &second.snapshot.reference,
        1,
    )
    .unwrap()
    .is_none());
    let prefix = staged.view(CHAIN).unwrap();
    let check = |unit: Unit, code: &str| {
        let expected = unit.snapshot.reference.clone();
        let result = replay_unit(&staged, unit, target.clone(), &target, &expected, 1);
        assert_eq!(result.unwrap_err().0, code);
        assert!(std::sync::Arc::ptr_eq(
            &prefix,
            &staged.view(CHAIN).unwrap()
        ));
    };
    let mut bad = second.clone();
    bad.snapshot.history_gaps[0].to += 1;
    check(bad, "SOLANA_BLOCK_HISTORY_MISMATCH");
    let mut bad = second.clone();
    bad.snapshot.history_gap_archive = None;
    check(bad, "SOLANA_BLOCK_HISTORY_MISMATCH");
    let mut bad = second.clone();
    bad.snapshot.reference.block.parent_hash = base.snapshot.reference.block.hash;
    check(bad, "BLOCK_CONTINUITY");
    let mut bad = second.clone();
    bad.snapshot.source = prefix.source.clone();
    check(bad, "SOLANA_BLOCK_SOURCE_MISMATCH");
    let mut bad = second;
    bad.normalized_facts = Some(xone_domain::facts::FactBatch {
        schema_version: 1,
        decoder_version: "unexpected".into(),
        blocks: Vec::new(),
        reverted_blocks: Vec::new(),
    });
    check(bad, "SOLANA_BLOCK_FACTS_UNEXPECTED");
}
