use super::*;
use std::cell::RefCell;

fn fixture() -> (Writer, ConfigSnapshot, Snapshot) {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    let base = crate::owner_baseline::snapshot(1_000_000);
    let r = &base.reference;
    cfg.config.service.solana_block_commits = true;
    cfg.config
        .journal
        .kafka
        .topics
        .insert(r.block.chain_key.clone(), "test.blocks".into());
    cfg.config.control.min_commit_remaining_ms = 4321;
    let writer = Writer {
        checkpoint_notice: None,
        lease: Lease {
            chain: r.block.chain_key.clone(),
            owner_service: r.owner_service.clone(),
            assignment: r.owner_assignment_version,
            holder: "test".into(),
            writer_epoch: r.writer_epoch,
            expires_ms: 100_000,
            generation: r.online_generation,
            canonical_epoch: r.canonical_epoch,
            journal_seq: 0,
        },
        producer: None,
        topic_id: "a".repeat(32),
        floor: None,
        floor_evidence: None,
        opened_gap_archive: None,
        takeover: false,
        renewed: Instant::now(),
    };
    (writer, cfg, base)
}

#[tokio::test]
async fn producer_slot_tracks_delivery_and_projection_outcomes() {
    let reference = crate::owner_baseline::snapshot(1).reference;
    let cursor = Cursor { topic: "t".into(), partition: 0, offset: 1 };
    let cases = [
        ("block_delivery", Publication::Block(reference.clone()), Err(err("KAFKA_COMMIT_OUTCOME_UNKNOWN")), false),
        ("block_projection", Publication::Block(reference.clone()), Ok(cursor.clone()), false),
        ("block_timeout", Publication::Block(reference.clone()), Ok(cursor.clone()), false),
        ("block_none", Publication::Block(reference.clone()), Ok(cursor.clone()), false),
        ("block_success", Publication::Block(reference.clone()), Ok(cursor.clone()), true),
        ("baseline_failure", Publication::Baseline, Err(err("CONTROL_UNAVAILABLE")), true),
        ("baseline_success", Publication::Baseline, Ok(cursor.clone()), true),
        ("revocation_failure", Publication::Revocation(reference.clone()), Err(err("CONTROL_UNAVAILABLE")), true),
        ("revocation_success", Publication::Revocation(reference), Ok(cursor.clone()), true),
    ];
    for (name, publication, delivery, expected_present) in cases {
        let mut slot = None;
        let mode = name;
        let result = publish_with_producer(&mut slot, 7_u8, &publication, delivery, move |delivery| async move {
            let cursor = delivery?;
            match mode {
                "block_projection" => Err(err("CONTROL_BLOCK_CAS_CONFLICT")),
                "block_timeout" => tokio::time::timeout(Duration::from_millis(1), async {
                    std::future::pending::<()>().await;
                    Ok(cursor)
                }).await.map_err(|_| err("CONTROL_DEADLINE"))?,
                "block_none" => Err(err("CONTROL_BLOCK_PROJECTION_REQUIRED")),
                _ => Ok(cursor),
            }
        }).await;
        assert_eq!(slot.is_some(), expected_present, "{name}");
        if name.starts_with("block_") && name != "block_success" {
            assert!(result.is_err(), "{name}");
        }
    }
}

fn unit(kind: &str, snapshot: Snapshot) -> Unit {
    Unit {
        kind: kind.to_owned(),
        snapshot,
        normalized_facts: None,
    }
}

fn next(writer: &Writer, cfg: &ConfigSnapshot, previous: &Snapshot) -> Snapshot {
    let mut bank = previous.clone();
    let block = &mut bank.reference.block;
    block.parent_hash = block.hash.clone();
    block.number_or_slot += 2;
    block.hash = bs58::encode([block.number_or_slot as u8; 32]).into_string();
    bank.source = format!("proof:{}", block.number_or_slot);
    writer
        .stamp_block(cfg, &previous.reference, &mut bank)
        .unwrap();
    bank
}

#[test]
fn installs_returned_lease_and_binds_next_predecessor_then_revokes() {
    let (mut writer, cfg, mut old) = fixture();
    writer
        .install_projection(unit(BASELINE, old.clone()), Ok(None))
        .unwrap();
    assert_eq!(writer.lease.journal_seq, 1);
    for seq in 2..=4 {
        let bank = next(&writer, &cfg, &old);
        assert_eq!(bank.reference.journal_seq, seq);
        assert_eq!(bank.reference.online_generation, 1);
        let mut projected = writer.lease.clone();
        projected.journal_seq = seq;
        projected.expires_ms += 100;
        writer
            .install_projection(unit(BLOCK, bank.clone()), Ok(Some(projected.clone())))
            .unwrap();
        assert_eq!(writer.lease.expires_ms, projected.expires_ms);
        assert_eq!(writer.lease.journal_seq, seq);
        assert_eq!(writer.committed_floor(), Some(&bank.reference));
        assert_eq!(
            writer.committed_floor_evidence(),
            Some(block_commit::evidence(&bank))
        );
        old = bank;
    }
    let revoked = writer.revocation(&old).unwrap();
    assert_eq!(revocation_predecessor(&revoked).unwrap(), old);
    assert_eq!(revoked.snapshot.reference.journal_seq, 5);
}

#[test]
fn failed_or_timed_out_projection_never_advances_floor_or_evidence() {
    for error in [
        "CONTROL_DEADLINE",
        "CONTROL_BLOCK_CAS_CONFLICT",
        "CONTROL_UNAVAILABLE",
    ] {
        let (mut writer, cfg, old) = fixture();
        writer
            .install_projection(unit(BASELINE, old.clone()), Ok(None))
            .unwrap();
        let bank = next(&writer, &cfg, &old);
        let result = writer.install_projection(unit(BLOCK, bank), Err(err(error)));
        assert_eq!(result.unwrap_err().0, error);
        assert_eq!(writer.committed_floor(), Some(&old.reference));
        assert_eq!(
            writer.committed_floor_evidence(),
            Some(block_commit::evidence(&old))
        );
        assert_eq!(writer.lease.journal_seq, 1);
        assert!(writer.block_head().takeover);
    }
}

#[tokio::test]
async fn both_callbacks_require_predecessor_then_server_lease_margin() {
    let (_, cfg, _) = fixture();
    for fail in ["none", "predecessor", "margin"] {
        let checks = RefCell::new(Vec::new());
        for callback in 1..=2 {
            let result = check_block_fences(
                async {
                    checks.borrow_mut().push(("predecessor", callback));
                    if callback == 2 && fail == "predecessor" {
                        return Err(err("LEASE_EXPIRED_OR_FENCED"));
                    }
                    Ok(())
                },
                &cfg,
                |remaining| async move {
                    assert_eq!(remaining, 4321);
                    if callback == 2 && fail == "margin" {
                        return Err(err("CONTROL_SCOPE_FENCE_CHANGED"));
                    }
                    Ok(())
                },
            )
            .await;
            match (callback, fail) {
                (2, "predecessor") => assert_eq!(result.unwrap_err().0, "LEASE_EXPIRED_OR_FENCED"),
                (2, "margin") => assert_eq!(result.unwrap_err().0, "CONTROL_SCOPE_FENCE_CHANGED"),
                _ => result.unwrap(),
            }
        }
        assert_eq!(*checks.borrow(), [("predecessor", 1), ("predecessor", 2)]);
    }
}

#[test]
fn writer_rechecks_exact_floor_proof_and_topic_before_publication() {
    let (mut writer, mut cfg, old) = fixture();
    writer
        .install_projection(unit(BASELINE, old.clone()), Ok(None))
        .unwrap();
    let bank = next(&writer, &cfg, &old);
    let mut wrong = bank.clone();
    wrong.source.clone_from(&old.source);
    assert!(writer.check_block(&cfg, &old.reference, &wrong).is_err());
    let mut stale = old.reference.clone();
    stale.block.hash.push('x');
    assert!(writer.check_block(&cfg, &stale, &bank).is_err());
    cfg.config.service.solana_block_commits = false;
    assert!(writer.check_block(&cfg, &old.reference, &bank).is_err());
    cfg.config.service.solana_block_commits = true;
    writer.takeover = true;
    assert!(writer.check_block(&cfg, &old.reference, &bank).is_err());
    writer.takeover = false;
    writer.topic_id.clear();
    assert_eq!(
        writer
            .check_block(&cfg, &old.reference, &bank)
            .unwrap_err()
            .0,
        "JOURNAL_TOPIC_BINDING_INVALID"
    );
}

impl Writer {
    // Exercise the production post-Kafka boundary with a deterministic delivery
    // result. The caller supplies the observed broker tail separately on reopen.
    pub(crate) async fn test_block_delivery(
        old: &Snapshot,
        block: Unit,
        cursor: Cursor,
        failure: &str,
    ) -> Result<()> {
        let (mut writer, cfg, _) = fixture();
        writer
            .install_projection(unit(BASELINE, old.clone()), Ok(None))
            .unwrap();
        let mut projected = writer.lease.clone();
        projected.journal_seq = block.snapshot.reference.journal_seq;
        let expected = block.snapshot.clone();
        let delivery = match failure {
            "callback" => check_block_fences(
                async { Err(err("LEASE_EXPIRED_OR_FENCED")) },
                &cfg,
                |_| async { panic!("predecessor failed") },
            )
            .await
            .map(|()| cursor),
            "unknown_aborted" | "unknown_committed" => Err(err("KAFKA_COMMIT_OUTCOME_UNKNOWN")),
            _ => Ok(cursor),
        };
        let result = writer
            .finish_publication(
                block,
                delivery,
                Duration::from_millis(20),
                async |_, topic, floor| {
                    assert_eq!(topic, "local-owner/solana:localnet");
                    assert_eq!(floor.kind, BLOCK);
                    assert_eq!(floor.reference, expected.reference);
                    assert_eq!(floor.source, expected.source);
                    assert_eq!(floor.next_offset, 14);
                    match failure {
                        "projection" => Err(err("CONTROL_BLOCK_CAS_CONFLICT")),
                        "timeout" => std::future::pending().await,
                        "before_apply" => Ok(Some(projected)),
                        _ => panic!("unacknowledged delivery reached projection"),
                    }
                },
            )
            .await;
        let installed = if failure == "before_apply" {
            &expected
        } else {
            old
        };
        assert_eq!(writer.committed_floor(), Some(&installed.reference));
        assert_eq!(writer.lease.journal_seq, installed.reference.journal_seq);
        assert_eq!(
            writer.committed_floor_evidence(),
            Some(block_commit::evidence(installed))
        );
        result.map(|_| ())
    }
}

#[test]
fn block_capacity_reserves_next_sequence_revocation_without_charging_for_baseline_kind() {
    use xone_kafka_transport::{encode_bootstrap, Bootstrap};
    let mut bank = crate::owner_baseline::snapshot(1_000_000);
    bank.reference.journal_seq = 127;
    let mut revoked = bank.clone();
    revoked.reference.journal_seq += 1;
    let cursor = Cursor {
        topic: "b".into(),
        partition: 0,
        offset: i64::MAX,
    };
    let max = [
        encode_unit(&unit(BLOCK, bank.clone())).unwrap().len(),
        encode_unit(&unit("ONLINE_SCOPE_REVOKED", revoked.clone()))
            .unwrap()
            .len(),
        encode_bootstrap(&Bootstrap {
            snapshot: bank.clone(),
            cursor: cursor.clone(),
        })
        .unwrap()
        .len(),
        encode_bootstrap(&Bootstrap {
            snapshot: revoked,
            cursor: cursor.clone(),
        })
        .unwrap()
        .len(),
    ]
    .into_iter()
    .max()
    .unwrap();
    assert_eq!(
        check_block_capacity(&bank, &cursor.topic, max - 1)
            .unwrap_err()
            .0,
        "JOURNAL_UNIT_LIMIT"
    );
    check_block_capacity(&bank, &cursor.topic, max).unwrap();
    assert_eq!(
        check_baseline_capacity(&bank, &cursor.topic, max)
            .unwrap_err()
            .0,
        "JOURNAL_UNIT_LIMIT"
    );
}
