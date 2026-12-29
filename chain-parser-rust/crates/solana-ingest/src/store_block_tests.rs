use super::Store;
use std::sync::{Arc, Mutex};
use xone_domain::{scope_hash, Snapshot};
use xone_kafka_transport::{Cursor, Unit};

fn next_block(previous: &Snapshot, slot: u64, sequence: u64) -> Snapshot {
    let mut next = previous.clone();
    next.reference.block.parent_hash = previous.reference.block.hash.clone();
    next.reference.block.number_or_slot = slot;
    next.reference.block.hash = bs58::encode([slot as u8; 32]).into_string();
    next.reference.journal_seq = sequence;
    next.source = format!("BLOCK_SOURCE_{slot}");
    for pool in &mut next.pools {
        if let Some(state) = pool.raydium_cpmm.as_mut() {
            state.bank_slot = slot;
            state.bank_unix_timestamp = next.reference.block.timestamp_ms / 1000;
        }
        if let Some(state) = pool.raydium_clmm.as_mut() {
            state.bank_slot = slot;
            state.bank_unix_timestamp = next.reference.block.timestamp_ms / 1000;
        }
        if let Some(state) = pool.orca_whirlpool.as_mut() {
            state.bank_slot = slot;
            state.bank_unix_timestamp = next.reference.block.timestamp_ms / 1000;
        }
    }
    next.reference.scope_hash = scope_hash(&next.pools).unwrap();
    next
}

fn apply_with_scope(db: &Arc<Mutex<Store>>, snapshot: Snapshot, kind: &str, offset: i64) {
    let cursor = Cursor {
        topic: "local-owner/solana:mainnet".into(),
        partition: 0,
        offset,
    };
    let unit = Unit {
        kind: kind.into(),
        snapshot,
        normalized_facts: None,
    };
    let scope_cursor = Cursor {
        offset: i64::try_from(unit.snapshot.reference.journal_seq).unwrap(),
        ..cursor.clone()
    };
    crate::owner_scope::prepare_test_scope(db.clone(), &unit, &scope_cursor).unwrap();
    let mut store = db.lock().unwrap();
    store.prepare(&unit).unwrap();
    store.apply_prepared(cursor).unwrap();
}

#[test]
fn baseline_then_same_generation_blocks_reopen_with_exact_head() {
    let baseline = crate::owner_baseline::snapshot(1_000_000);
    let path = std::env::temp_dir().join(format!(
        "solana-store-blocks-{}-{}",
        std::process::id(),
        xone_observability::now_ms()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(
            &path,
            &baseline.reference.owner_service,
            baseline.reference.owner_assignment_version,
        )
        .unwrap(),
    ));
    apply_with_scope(&db, baseline.clone(), "ONLINE_BASELINE_COMMIT", 1);
    let mut previous = baseline;
    for index in 1..=5u64 {
        let next = next_block(&previous, 100 + index * 2, index + 1);
        apply_with_scope(&db, next.clone(), "BLOCK_COMMIT", (index + 1) as i64);
        let store = db.lock().unwrap();
        assert_eq!(store.previous(), Some(next.reference.clone()));
        assert!(store.prepared().unwrap().is_none());
        assert_eq!(store.current().unwrap().reference, next.reference);
        previous = next;
    }
    let journal = db.lock().unwrap().journal(0, 16).unwrap();
    assert_eq!(journal.len(), 6);
    assert_eq!(journal[0].kind, "ONLINE_BASELINE_COMMIT");
    assert!(journal[1..]
        .iter()
        .all(|record| record.kind == "BLOCK_COMMIT"));
    drop(db);

    let mut reopened = Store::open(
        &path,
        &previous.reference.owner_service,
        previous.reference.owner_assignment_version,
    )
    .unwrap();
    assert_eq!(reopened.previous(), Some(previous.reference.clone()));
    assert_eq!(
        reopened.persisted_snapshot().unwrap().unwrap().reference,
        previous.reference
    );
    assert_eq!(
        reopened
            .db
            .get(b"online/cursor")
            .unwrap()
            .map(|bytes| serde_json::from_slice::<Cursor>(&bytes).unwrap().offset),
        Some(6)
    );
    reopened.reopen().unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn block_rejection_keeps_state_and_accepts_following_valid_block() {
    let baseline = crate::owner_baseline::snapshot(1_000_000);
    let path = std::env::temp_dir().join(format!(
        "solana-store-block-reject-{}-{}",
        std::process::id(),
        xone_observability::now_ms()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(
            &path,
            &baseline.reference.owner_service,
            baseline.reference.owner_assignment_version,
        )
        .unwrap(),
    ));
    apply_with_scope(&db, baseline.clone(), "ONLINE_BASELINE_COMMIT", 1);
    let valid = next_block(&baseline, 102, 2);
    for (invalid, code) in [
        (
            {
                let mut s = valid.clone();
                s.reference.journal_seq = 3;
                s
            },
            "BLOCK_SEQUENCE_GAP",
        ),
        (
            {
                let mut s = valid.clone();
                s.reference.block.parent_hash = "wrong-parent".into();
                s
            },
            "BLOCK_PARENT_MISMATCH",
        ),
        (
            {
                let mut s = valid.clone();
                s.reference.online_generation += 1;
                s
            },
            "BLOCK_GENERATION_MISMATCH",
        ),
    ] {
        let result = db.lock().unwrap().prepare(&Unit {
            kind: "BLOCK_COMMIT".into(),
            snapshot: invalid.clone(),
            normalized_facts: None,
        });
        assert_eq!(result.unwrap_err().0, code);
        assert!(db.lock().unwrap().prepared().unwrap().is_none());
        assert_eq!(
            db.lock().unwrap().previous(),
            Some(baseline.reference.clone())
        );
    }
    let before_invalid_cursor = db.lock().unwrap().persisted_snapshot().unwrap().unwrap();
    assert_eq!(
        db.lock()
            .unwrap()
            .publish_block(
                valid.clone(),
                Cursor {
                    topic: String::new(),
                    partition: 1,
                    offset: 0,
                },
            )
            .unwrap_err()
            .0,
        "JOURNAL_CURSOR_INVALID"
    );
    assert_eq!(
        db.lock().unwrap().persisted_snapshot().unwrap().unwrap(),
        before_invalid_cursor
    );
    assert_eq!(
        db.lock()
            .unwrap()
            .publish_block(
                valid.clone(),
                Cursor {
                    topic: "local-owner/solana:mainnet".into(),
                    partition: 0,
                    offset: 2,
                },
            )
            .unwrap_err()
            .0,
        "SCOPE_PROOF_REQUIRED"
    );
    assert!(db.lock().unwrap().prepared().unwrap().is_none());
    apply_with_scope(&db, valid.clone(), "BLOCK_COMMIT", 2);
    assert_eq!(db.lock().unwrap().previous(), Some(valid.reference));
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

fn durable_bytes(store: &Store) -> std::collections::BTreeMap<Vec<u8>, Vec<u8>> {
    store
        .db
        .iterator(rocksdb::IteratorMode::Start)
        .map(|row| row.unwrap())
        .map(|(key, value)| (key.to_vec(), value.to_vec()))
        .collect()
}

fn matrix_case(mutator: impl FnOnce(&mut Snapshot), expected: &str) {
    let baseline = crate::owner_baseline::snapshot(xone_observability::now_ms());
    let path = std::env::temp_dir().join(format!(
        "solana-store-block-matrix-{}-{}",
        std::process::id(),
        xone_observability::now_ms()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(
            &path,
            &baseline.reference.owner_service,
            baseline.reference.owner_assignment_version,
        )
        .unwrap(),
    ));
    apply_with_scope(&db, baseline.clone(), "ONLINE_BASELINE_COMMIT", 1);
    let mut invalid = next_block(&baseline, 102, 2);
    mutator(&mut invalid);
    let before = durable_bytes(&db.lock().unwrap());
    let result = db.lock().unwrap().prepare(&Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: invalid,
        normalized_facts: None,
    });
    assert_eq!(result.unwrap_err().0, expected);
    assert_eq!(durable_bytes(&db.lock().unwrap()), before, "{expected}");
    assert!(db.lock().unwrap().prepared().unwrap().is_none());
    let valid = next_block(&baseline, 102, 2);
    apply_with_scope(&db, valid, "BLOCK_COMMIT", 2);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn block_validation_rejects_each_reference_and_payload_rule_without_mutation() {
    matrix_case(
        |s| s.reference.online_generation += 1,
        "BLOCK_GENERATION_MISMATCH",
    );
    matrix_case(
        |s| s.reference.writer_epoch += 1,
        "BLOCK_WRITER_EPOCH_MISMATCH",
    );
    matrix_case(
        |s| s.reference.canonical_epoch += 1,
        "BLOCK_CANONICAL_EPOCH_MISMATCH",
    );
    matrix_case(
        |s| {
            s.pools[0].pool_id = "other-pool".into();
            s.reference.scope_hash = scope_hash(&s.pools).unwrap();
        },
        "BLOCK_SCOPE_MISMATCH",
    );
    matrix_case(
        |s| s.reference.adapter_set_hash.push('x'),
        "BLOCK_ADAPTER_MISMATCH",
    );
    // Snapshot::validate checks the owner identity before the BLOCK-specific
    // predecessor checks, so preserve its established domain error here.
    matrix_case(|s| s.reference.owner_service.push('x'), "OWNER_MISMATCH");
    matrix_case(
        |s| s.reference.owner_assignment_version += 1,
        "OWNER_MISMATCH",
    );
    matrix_case(|s| s.reference.schema_version = 0, "UNKNOWN_SCHEMA");
    matrix_case(|s| s.reference.journal_seq += 1, "BLOCK_SEQUENCE_GAP");
    matrix_case(
        |s| s.reference.block.parent_hash = "wrong-parent".into(),
        "BLOCK_PARENT_MISMATCH",
    );
    matrix_case(
        |s| s.reference.block.number_or_slot = 100,
        "BLOCK_SLOT_NOT_INCREASING",
    );
    matrix_case(
        |s| s.reference.block.number_or_slot = 99,
        "BLOCK_SLOT_NOT_INCREASING",
    );
    matrix_case(
        |s| s.source = crate::owner_baseline::snapshot(1).source,
        "BLOCK_SOURCE_NOT_NEW",
    );
    matrix_case(
        |s| {
            s.history_gaps = vec![xone_domain::Gap {
                from: 1,
                to: 2,
                reason: "test".into(),
            }]
        },
        "BLOCK_HISTORY_GAPS_MISMATCH",
    );
    matrix_case(
        |s| {
            s.history_gap_archive = Some(xone_domain::HistoryGapArchiveRef {
                through: 1,
                sha256: "a".repeat(64),
            })
        },
        "BLOCK_HISTORY_ARCHIVE_MISMATCH",
    );
}

#[test]
fn block_normalized_facts_and_sequence_overflow_leave_state_untouched() {
    let baseline = crate::owner_baseline::snapshot(xone_observability::now_ms());
    let path = std::env::temp_dir().join(format!(
        "solana-store-block-facts-{}-{}",
        std::process::id(),
        xone_observability::now_ms()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(
            &path,
            &baseline.reference.owner_service,
            baseline.reference.owner_assignment_version,
        )
        .unwrap(),
    ));
    apply_with_scope(&db, baseline.clone(), "ONLINE_BASELINE_COMMIT", 1);
    let valid = next_block(&baseline, 102, 2);
    let before = durable_bytes(&db.lock().unwrap());
    let facts = xone_domain::facts::FactBatch {
        schema_version: 1,
        decoder_version: "test".into(),
        blocks: Vec::new(),
        reverted_blocks: Vec::new(),
    };
    let result = db.lock().unwrap().prepare(&Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: valid.clone(),
        normalized_facts: Some(facts),
    });
    assert_eq!(result.unwrap_err().0, "BLOCK_NORMALIZED_FACTS_UNSUPPORTED");
    assert_eq!(durable_bytes(&db.lock().unwrap()), before);

    let mut max_snapshot = baseline.clone();
    max_snapshot.reference.journal_seq = u64::MAX;
    let max_record = db
        .lock()
        .unwrap()
        .db
        .get(format!("journal/{:020}", baseline.reference.journal_seq))
        .unwrap()
        .unwrap();
    {
        let store = db.lock().unwrap();
        store
            .db
            .put(
                b"online/current",
                serde_json::to_vec(&max_snapshot).unwrap(),
            )
            .unwrap();
        let mut record: xone_domain::Record = serde_json::from_slice(&max_record).unwrap();
        record.reference = max_snapshot.reference.clone();
        store
            .db
            .put(
                format!("journal/{:020}", u64::MAX),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
    }
    let before_overflow = durable_bytes(&db.lock().unwrap());
    let mut overflow = valid;
    overflow.reference.journal_seq = u64::MAX;
    let result = db.lock().unwrap().prepare(&Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: overflow,
        normalized_facts: None,
    });
    assert_eq!(result.unwrap_err().0, "BLOCK_SEQUENCE_OVERFLOW");
    assert_eq!(durable_bytes(&db.lock().unwrap()), before_overflow);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

fn predecessor_case(kind: &str, expected: &str) {
    let baseline = crate::owner_baseline::snapshot(xone_observability::now_ms());
    let path = std::env::temp_dir().join(format!(
        "solana-store-block-predecessor-{}-{}",
        std::process::id(),
        xone_observability::now_ms()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(
            &path,
            &baseline.reference.owner_service,
            baseline.reference.owner_assignment_version,
        )
        .unwrap(),
    ));
    apply_with_scope(&db, baseline.clone(), "ONLINE_BASELINE_COMMIT", 1);
    let key = super::journal_key(baseline.reference.journal_seq);
    let original = db.lock().unwrap().db.get(&key).unwrap().unwrap();
    {
        let mut store = db.lock().unwrap();
        let mut batch = rocksdb::WriteBatch::default();
        match kind {
            "missing" => batch.delete(&key),
            "corrupt" => batch.put(&key, b"corrupt"),
            "mismatch" => {
                let mut record: xone_domain::Record = serde_json::from_slice(&original).unwrap();
                record.reference.block.hash = "wrong-record-reference".into();
                batch.put(&key, serde_json::to_vec(&record).unwrap());
            }
            "type" => {
                let mut record: xone_domain::Record = serde_json::from_slice(&original).unwrap();
                record.kind = "ONLINE_SCOPE_REVOKED".into();
                batch.put(&key, serde_json::to_vec(&record).unwrap());
            }
            _ => unreachable!(),
        }
        store.owner_write(batch).unwrap();
    }
    let valid = next_block(&baseline, 102, 2);
    let before = durable_bytes(&db.lock().unwrap());
    let result = db.lock().unwrap().prepare(&Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: valid.clone(),
        normalized_facts: None,
    });
    assert_eq!(result.unwrap_err().0, expected);
    assert_eq!(durable_bytes(&db.lock().unwrap()), before);
    {
        let mut store = db.lock().unwrap();
        let mut batch = rocksdb::WriteBatch::default();
        batch.put(&key, &original);
        store.owner_write(batch).unwrap();
    }
    apply_with_scope(&db, valid, "BLOCK_COMMIT", 2);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn block_predecessor_record_integrity_is_required() {
    predecessor_case("missing", "BLOCK_PREDECESSOR_RECORD_MISSING");
    predecessor_case("corrupt", "BLOCK_PREDECESSOR_RECORD_CORRUPT");
    predecessor_case("mismatch", "BLOCK_PREDECESSOR_MISMATCH");
    predecessor_case("type", "BLOCK_PREDECESSOR_KIND");
}

#[test]
fn scope_proof_is_bank_specific_and_reopen_reuses_prepared_cursor() {
    let baseline = crate::owner_baseline::snapshot(xone_observability::now_ms());
    let path = std::env::temp_dir().join(format!(
        "solana-store-block-scope-{}-{}",
        std::process::id(),
        xone_observability::now_ms()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(
            &path,
            &baseline.reference.owner_service,
            baseline.reference.owner_assignment_version,
        )
        .unwrap(),
    ));
    apply_with_scope(&db, baseline.clone(), "ONLINE_BASELINE_COMMIT", 1);

    let bank_a = next_block(&baseline, 102, 2);
    apply_with_scope(&db, bank_a.clone(), "BLOCK_COMMIT", 2);
    let bank_b = next_block(&bank_a, 105, 3);
    let b_unit = Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: bank_b.clone(),
        normalized_facts: None,
    };
    let b_cursor = Cursor {
        topic: "local-owner/solana:mainnet".into(),
        partition: 0,
        offset: 3,
    };
    {
        let mut store = db.lock().unwrap();
        store.prepare(&b_unit).unwrap();
        assert_eq!(
            store.apply_prepared(b_cursor.clone()).unwrap_err().0,
            "SCOPE_PROOF_REQUIRED"
        );
        assert!(store.prepared().unwrap().is_some());
        store.discard_prepared().unwrap();
    }
    crate::owner_scope::prepare_test_scope(db.clone(), &b_unit, &b_cursor).unwrap();
    {
        let mut store = db.lock().unwrap();
        store.prepare(&b_unit).unwrap();
        let before = durable_bytes(&store);
        for wrong in [
            Cursor {
                offset: 2,
                ..b_cursor.clone()
            },
            Cursor {
                offset: 1,
                ..b_cursor.clone()
            },
            Cursor {
                topic: "test.another-topic".into(),
                offset: 8,
                ..b_cursor.clone()
            },
        ] {
            assert_eq!(
                store.apply_prepared(wrong).unwrap_err().0,
                "BLOCK_CURSOR_NOT_ADVANCING"
            );
            assert_eq!(durable_bytes(&store), before);
            assert!(store.prepared().unwrap().is_some());
            assert_eq!(store.current().as_ref(), Some(&bank_a));
        }
        // Store rejects nonzero partitions before scope validation. Exercise
        // the scope check itself as well, with an otherwise advancing cursor.
        let wrong_partition = Cursor {
            partition: 1,
            offset: 8,
            ..b_cursor.clone()
        };
        assert_eq!(
            crate::owner_scope::apply_scope_batch(
                &store,
                &bank_b,
                Some(&wrong_partition),
                "BLOCK_COMMIT",
                &mut rocksdb::WriteBatch::default(),
            )
            .unwrap_err()
            .0,
            "BLOCK_CURSOR_NOT_ADVANCING"
        );
        assert_eq!(durable_bytes(&store), before);
        let advanced = Cursor {
            offset: 8,
            ..b_cursor.clone()
        };
        store.apply_prepared(advanced.clone()).unwrap();
        assert_eq!(store.bootstrap_head().unwrap().1, advanced);
    }
    {
        let store = db.lock().unwrap();
        assert_eq!(store.current().unwrap().reference, bank_b.reference);
        assert!(store.check_scope_snapshot(&bank_b.reference).is_ok());
        assert_eq!(
            store.check_scope_snapshot(&bank_a.reference).unwrap_err().0,
            "SCOPE_COMMIT_ATTEMPT_CHANGED"
        );
    }
    assert_eq!(
        crate::owner_scope::after_apply(&db.lock().unwrap(), &bank_a, "BLOCK_COMMIT")
            .unwrap_err()
            .0,
        "SCOPE_PROOF_REQUIRED"
    );

    let bank_c = next_block(&bank_b, 109, 4);
    let c_cursor = Cursor {
        topic: "local-owner/solana:mainnet".into(),
        partition: 0,
        offset: 4,
    };
    let c_unit = Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: bank_c.clone(),
        normalized_facts: None,
    };
    crate::owner_scope::prepare_test_scope(db.clone(), &c_unit, &c_cursor).unwrap();
    db.lock().unwrap().prepare(&c_unit).unwrap();
    db.lock().unwrap().reopen().unwrap();
    let physical = Cursor {
        offset: 13,
        ..c_cursor
    };
    let mut store = db.lock().unwrap();
    let before = durable_bytes(&store);
    assert_eq!(
        store
            .apply_prepared(Cursor {
                offset: 8,
                ..physical.clone()
            })
            .unwrap_err()
            .0,
        "BLOCK_CURSOR_NOT_ADVANCING"
    );
    assert_eq!(durable_bytes(&store), before);
    store.apply_prepared(physical.clone()).unwrap();
    assert_eq!(store.cursor, Some(physical));
    assert!(store.current().is_none());
    assert_eq!(store.previous(), Some(bank_c.reference.clone()));
    assert!(store.prepared().unwrap().is_none());
    store.mark_uncertain();
    assert_eq!(
        store
            .prepare(&Unit {
                kind: "BLOCK_COMMIT".into(),
                snapshot: next_block(&bank_c, 110, 5),
                normalized_facts: None,
            })
            .unwrap_err()
            .0,
        "OWNER_REOPEN_RECONCILE_REQUIRED"
    );
    drop(store);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn block_wal_evidence_must_match_scope_even_when_journal_advances() {
    let baseline = crate::owner_baseline::snapshot(xone_observability::now_ms());
    let path = std::env::temp_dir().join(format!(
        "solana-block-wal-{}-{}",
        std::process::id(),
        xone_observability::now_ms()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(
            &path,
            &baseline.reference.owner_service,
            baseline.reference.owner_assignment_version,
        )
        .unwrap(),
    ));
    apply_with_scope(&db, baseline.clone(), "ONLINE_BASELINE_COMMIT", 3);
    let mut bank = next_block(&baseline, 101, 2);
    bank.source = serde_json::json!({
        "version": 1, "kind": "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK",
        "source_id": "source", "session_id": "wal-test",
        "proto_commit": crate::stream::PROJECTION_SCHEMA_COMMIT,
        "bank_id": 201, "wal_generation": 1, "wal_cursor": 14,
        "wal_record_sha256": "a".repeat(64), "manifest_sha256": "b".repeat(64),
        "catalog_revision": 1, "catalog_identity": "c".repeat(64)
    })
    .to_string();
    let unit = Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: bank.clone(),
        normalized_facts: None,
    };
    let position = Cursor {
        topic: "local-owner/solana:mainnet".into(),
        partition: 0,
        offset: 8,
    };
    for wal in [13, 14] {
        let scope = Cursor {
            offset: wal,
            ..position.clone()
        };
        crate::owner_scope::prepare_test_scope(db.clone(), &unit, &scope).unwrap();
        let mut store = db.lock().unwrap();
        if wal == 13 {
            let before = durable_bytes(&store);
            assert_eq!(
                store.apply_prepared(position.clone()).unwrap_err().0,
                "SCOPE_WAL_CURSOR_MISMATCH"
            );
            assert_eq!(durable_bytes(&store), before);
            assert_eq!(store.current().as_ref(), Some(&baseline));
            store.discard_prepared().unwrap();
        } else {
            store.apply_prepared(position.clone()).unwrap();
            assert_eq!(store.bootstrap_head().unwrap().1, position);
            assert_eq!(store.committed_wal().unwrap().cursor.sequence, 14);
        }
    }
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn fixed_seed_model_runs_two_hundred_mixed_store_groups() {
    fn advance(seed: &mut u64) -> u64 {
        *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        *seed
    }
    fn block_for(previous: &Snapshot, seed: &mut u64) -> Snapshot {
        let jump = 1 + advance(seed) % 1000;
        next_block(
            previous,
            previous.reference.block.number_or_slot + jump,
            previous.reference.journal_seq + 1,
        )
    }
    fn cursor(offset: u64) -> Cursor {
        Cursor {
            topic: "local-owner/solana:mainnet".into(),
            partition: 0,
            offset: offset as i64,
        }
    }

    let mut seed = 0x9e37_79b9_u64;
    let mut action_counts = [0_u64; 9];
    let mut distinct_sequences = std::collections::BTreeSet::new();
    let mut reopen_after_three = 0_u64;
    let mut block_after_reopen = 0_u64;
    let mut block_after_revoke = 0_u64;
    let mut invalid_codes = std::collections::BTreeSet::new();
    let invalid_total = 15_u64;

    for group in 0..200_u64 {
        let baseline = crate::owner_baseline::snapshot(1_000_000 + group);
        let path = std::env::temp_dir().join(format!(
            "solana-store-block-model-{}-{}",
            std::process::id(),
            group
        ));
        let db = Arc::new(Mutex::new(
            Store::open(
                &path,
                &baseline.reference.owner_service,
                baseline.reference.owner_assignment_version,
            )
            .unwrap(),
        ));
        // Keep the action stream independent of physical positions. Start
        // beyond every possible sequence in this group, including revocations.
        let mut offset_seed = 0x61a3_c802_1648_3a77_u64 ^ group;
        let first = 100 + (advance(&mut offset_seed) >> 32) % 64;
        apply_with_scope(
            &db,
            baseline.clone(),
            "ONLINE_BASELINE_COMMIT",
            first as i64,
        );

        let mut previous = baseline.clone();
        let mut expected_current = Some(baseline.reference.clone());
        let mut expected_cursor = Some(cursor(first));
        let mut expected_journal = vec![(
            "ONLINE_BASELINE_COMMIT".to_string(),
            baseline.reference.clone(),
        )];
        let mut expected_prepared = false;
        let mut predecessor_kind = "ONLINE_BASELINE_COMMIT";
        let mut scope_ready = true;
        let mut consecutive_blocks = 0_u64;
        let mut reset_kind = 0_u8;
        let mut force_block_after_revoke = false;
        let step_count = 10 + (advance(&mut seed) % 16) as usize;
        let mut sequence = Vec::with_capacity(step_count);
        for _ in 0..step_count {
            // Every step is selected from the fixed-seed stream. BLOCKs are
            // weighted upward so the model exercises long same-generation
            // tails often enough to hit the reopen and revoke assertions,
            // while every other action remains reachable in every run.
            let roll = advance(&mut seed) % 14;
            let action = match roll {
                0..=5 => 0, // valid BLOCK
                6 => 1,     // invalid BLOCK
                7 => 2,     // reopen
                8 => 3,     // revoke
                9 => 4,     // new baseline
                10 => 5,    // prepare, reopen, apply with same cursor
                11 => 6,    // prepare then discard
                12 => 7,    // wrong cursor
                _ => 8,     // missing proof
            };
            sequence.push(action);
        }
        distinct_sequences.insert(
            sequence
                .iter()
                .map(|action| char::from(b'0' + *action))
                .collect::<String>(),
        );

        for step in 0..sequence.len() {
            let mut action = sequence[step];
            if force_block_after_revoke {
                action = 8;
                force_block_after_revoke = false;
            }
            if consecutive_blocks >= 3 && action != 5 {
                action = 2;
                reopen_after_three += 1;
                consecutive_blocks = 0;
            }
            action_counts[action as usize] += 1;

            if expected_prepared && action != 5 && action != 7 {
                db.lock().unwrap().discard_prepared().unwrap();
                expected_prepared = false;
            }

            let state_before = durable_bytes(&db.lock().unwrap());
            let last_offset = expected_cursor.as_ref().unwrap().offset;
            let stride = 1 + (advance(&mut offset_seed) >> 32) % 16;
            let proposed = cursor(last_offset as u64 + stride);
            match action {
                0 => {
                    let next = block_for(&previous, &mut seed);
                    let expected = if predecessor_kind == "ONLINE_SCOPE_REVOKED" {
                        Some("BLOCK_PREDECESSOR_KIND")
                    } else if !scope_ready {
                        Some("SCOPE_PROOF_REQUIRED")
                    } else {
                        None
                    };
                    if let Some(code) = expected {
                        let unit = Unit {
                            kind: "BLOCK_COMMIT".into(),
                            snapshot: next.clone(),
                            normalized_facts: None,
                        };
                        let result = db.lock().unwrap().prepare(&unit);
                        if code == "SCOPE_PROOF_REQUIRED" {
                            assert!(result.is_ok());
                            let before_apply = durable_bytes(&db.lock().unwrap());
                            let result = db.lock().unwrap().apply_prepared(proposed);
                            assert_eq!(result.unwrap_err().0, code);
                            assert_eq!(durable_bytes(&db.lock().unwrap()), before_apply);
                            db.lock().unwrap().discard_prepared().unwrap();
                        } else {
                            assert_eq!(result.unwrap_err().0, code);
                        }
                        assert_eq!(durable_bytes(&db.lock().unwrap()), state_before);
                        expected_prepared = false;
                        consecutive_blocks = 0;
                    } else {
                        apply_with_scope(&db, next.clone(), "BLOCK_COMMIT", proposed.offset);
                        previous = next.clone();
                        expected_current = Some(next.reference.clone());
                        expected_cursor = Some(proposed);
                        expected_journal.push(("BLOCK_COMMIT".into(), next.reference.clone()));
                        expected_prepared = false;
                        predecessor_kind = "BLOCK_COMMIT";
                        consecutive_blocks += 1;
                        if reset_kind == 1 {
                            block_after_reopen += 1;
                        } else if reset_kind == 2 {
                            block_after_revoke += 1;
                        }
                        reset_kind = 0;
                    }
                }
                1 => {
                    let next = block_for(&previous, &mut seed);
                    let variant = advance(&mut seed) % invalid_total;
                    let mut invalid = next.clone();
                    let expected = if predecessor_kind == "ONLINE_SCOPE_REVOKED" {
                        "BLOCK_PREDECESSOR_KIND"
                    } else {
                        match variant {
                            0 => {
                                invalid.reference.online_generation += 1;
                                "BLOCK_GENERATION_MISMATCH"
                            }
                            1 => {
                                invalid.reference.writer_epoch += 1;
                                "BLOCK_WRITER_EPOCH_MISMATCH"
                            }
                            2 => {
                                invalid.reference.canonical_epoch += 1;
                                "BLOCK_CANONICAL_EPOCH_MISMATCH"
                            }
                            3 => {
                                invalid.pools[0].pool_id = "random-pool".into();
                                invalid.reference.scope_hash = scope_hash(&invalid.pools).unwrap();
                                "BLOCK_SCOPE_MISMATCH"
                            }
                            4 => {
                                invalid.reference.adapter_set_hash.push('x');
                                "BLOCK_ADAPTER_MISMATCH"
                            }
                            5 => {
                                invalid.reference.owner_service.push('x');
                                "OWNER_MISMATCH"
                            }
                            6 => {
                                invalid.reference.owner_assignment_version += 1;
                                "OWNER_MISMATCH"
                            }
                            7 => {
                                invalid.reference.schema_version = 0;
                                "UNKNOWN_SCHEMA"
                            }
                            8 => {
                                invalid.reference.journal_seq += 1;
                                "BLOCK_SEQUENCE_GAP"
                            }
                            9 => {
                                invalid.reference.block.parent_hash = "bad-parent".into();
                                "BLOCK_PARENT_MISMATCH"
                            }
                            10 => {
                                invalid.reference.block.number_or_slot =
                                    previous.reference.block.number_or_slot;
                                "BLOCK_SLOT_NOT_INCREASING"
                            }
                            11 => {
                                invalid.reference.block.number_or_slot =
                                    previous.reference.block.number_or_slot - 1;
                                "BLOCK_SLOT_NOT_INCREASING"
                            }
                            12 => {
                                invalid.source = previous.source.clone();
                                "BLOCK_SOURCE_NOT_NEW"
                            }
                            13 => {
                                invalid.history_gaps = vec![xone_domain::Gap {
                                    from: 1,
                                    to: 2,
                                    reason: "random".into(),
                                }];
                                "BLOCK_HISTORY_GAPS_MISMATCH"
                            }
                            _ => {
                                invalid.history_gap_archive =
                                    Some(xone_domain::HistoryGapArchiveRef {
                                        through: 1,
                                        sha256: "a".repeat(64),
                                    });
                                "BLOCK_HISTORY_ARCHIVE_MISMATCH"
                            }
                        }
                    };
                    let result = db.lock().unwrap().prepare(&Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: invalid,
                        normalized_facts: None,
                    });
                    assert_eq!(result.unwrap_err().0, expected);
                    invalid_codes.insert(expected);
                    assert_eq!(durable_bytes(&db.lock().unwrap()), state_before);
                }
                2 => {
                    db.lock().unwrap().reopen().unwrap();
                    expected_current = None;
                    scope_ready = false;
                    reset_kind = 1;
                    consecutive_blocks = 0;
                }
                3 => {
                    let revoked = db.lock().unwrap().persisted_snapshot().unwrap().unwrap();
                    db.lock().unwrap().revoke_local(revoked.clone()).unwrap();
                    previous = revoked;
                    previous.reference.journal_seq += 1;
                    expected_current = None;
                    expected_journal
                        .push(("ONLINE_SCOPE_REVOKED".into(), previous.reference.clone()));
                    expected_prepared = false;
                    predecessor_kind = "ONLINE_SCOPE_REVOKED";
                    scope_ready = false;
                    reset_kind = 2;
                    consecutive_blocks = 0;
                    force_block_after_revoke = true;
                }
                4 => {
                    let mut next = previous.clone();
                    next.reference.online_generation += 1;
                    next.reference.journal_seq += 1;
                    next.reference.block.parent_hash = previous.reference.block.hash.clone();
                    next.reference.block.number_or_slot += 1 + advance(&mut seed) % 1000;
                    next.reference.block.hash =
                        bs58::encode([advance(&mut seed) as u8; 32]).into_string();
                    next.source = format!("MODEL_BASELINE_{group}_{step}_{}", advance(&mut seed));
                    db.lock().unwrap().publish_baseline(next.clone()).unwrap();
                    previous = next.clone();
                    expected_current = Some(next.reference.clone());
                    expected_journal.push(("ONLINE_BASELINE_COMMIT".into(), next.reference));
                    predecessor_kind = "ONLINE_BASELINE_COMMIT";
                    scope_ready = false;
                    reset_kind = 0;
                    consecutive_blocks = 0;
                }
                5 => {
                    let next = block_for(&previous, &mut seed);
                    let expected = if predecessor_kind == "ONLINE_SCOPE_REVOKED" {
                        "BLOCK_PREDECESSOR_KIND"
                    } else if !scope_ready {
                        "SCOPE_PROOF_REQUIRED"
                    } else {
                        let unit = Unit {
                            kind: "BLOCK_COMMIT".into(),
                            snapshot: next.clone(),
                            normalized_facts: None,
                        };
                        let c = cursor(next.reference.journal_seq);
                        crate::owner_scope::prepare_test_scope(db.clone(), &unit, &c).unwrap();
                        db.lock().unwrap().prepare(&unit).unwrap();
                        db.lock().unwrap().reopen().unwrap();
                        db.lock().unwrap().apply_prepared(proposed.clone()).unwrap();
                        if consecutive_blocks >= 3 {
                            reopen_after_three += 1;
                        }
                        previous = next.clone();
                        expected_current = None;
                        expected_cursor = Some(proposed.clone());
                        expected_journal.push(("BLOCK_COMMIT".into(), next.reference.clone()));
                        expected_prepared = false;
                        scope_ready = false;
                        reset_kind = 1;
                        predecessor_kind = "BLOCK_COMMIT";
                        consecutive_blocks = 0;
                        ""
                    };
                    if !expected.is_empty() {
                        let result = db.lock().unwrap().prepare(&Unit {
                            kind: "BLOCK_COMMIT".into(),
                            snapshot: next,
                            normalized_facts: None,
                        });
                        if expected == "BLOCK_PREDECESSOR_KIND" {
                            assert_eq!(result.unwrap_err().0, expected);
                            assert_eq!(durable_bytes(&db.lock().unwrap()), state_before);
                        } else {
                            assert!(result.is_ok());
                            db.lock().unwrap().reopen().unwrap();
                            expected_current = None;
                            let result = db.lock().unwrap().apply_prepared(proposed);
                            assert_eq!(result.unwrap_err().0, expected);
                            db.lock().unwrap().discard_prepared().unwrap();
                            expected_prepared = false;
                        }
                    }
                }
                6 => {
                    let next = block_for(&previous, &mut seed);
                    let unit = Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: next.clone(),
                        normalized_facts: None,
                    };
                    if predecessor_kind == "ONLINE_SCOPE_REVOKED" {
                        let result = db.lock().unwrap().prepare(&unit);
                        assert_eq!(result.unwrap_err().0, "BLOCK_PREDECESSOR_KIND");
                        assert_eq!(durable_bytes(&db.lock().unwrap()), state_before);
                    } else {
                        if scope_ready {
                            let c = cursor(next.reference.journal_seq);
                            crate::owner_scope::prepare_test_scope(db.clone(), &unit, &c).unwrap();
                        }
                        db.lock().unwrap().prepare(&unit).unwrap();
                        db.lock().unwrap().discard_prepared().unwrap();
                        expected_prepared = false;
                    }
                }
                7 => {
                    let next = block_for(&previous, &mut seed);
                    let unit = Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: next.clone(),
                        normalized_facts: None,
                    };
                    let c = cursor(next.reference.journal_seq);
                    if scope_ready && predecessor_kind != "ONLINE_SCOPE_REVOKED" {
                        crate::owner_scope::prepare_test_scope(db.clone(), &unit, &c).unwrap();
                    }
                    let result = db.lock().unwrap().prepare(&unit);
                    if predecessor_kind == "ONLINE_SCOPE_REVOKED" {
                        assert_eq!(result.unwrap_err().0, "BLOCK_PREDECESSOR_KIND");
                        assert_eq!(durable_bytes(&db.lock().unwrap()), state_before);
                        if reset_kind == 2 {
                            block_after_revoke += 1;
                        }
                    } else {
                        assert!(result.is_ok());
                        let wrong = match (advance(&mut offset_seed) >> 32) % 3 {
                            0 => Cursor {
                                offset: last_offset,
                                ..proposed
                            },
                            1 => Cursor {
                                offset: last_offset - 1,
                                ..proposed
                            },
                            _ => Cursor {
                                topic: "test.other-topic".into(),
                                ..proposed
                            },
                        };
                        let before_apply = durable_bytes(&db.lock().unwrap());
                        let result = db.lock().unwrap().apply_prepared(wrong);
                        let expected = if scope_ready {
                            "BLOCK_CURSOR_NOT_ADVANCING"
                        } else {
                            "SCOPE_PROOF_REQUIRED"
                        };
                        assert_eq!(result.unwrap_err().0, expected);
                        assert_eq!(durable_bytes(&db.lock().unwrap()), before_apply);
                        db.lock().unwrap().discard_prepared().unwrap();
                        expected_prepared = false;
                    }
                }
                8 => {
                    let next = block_for(&previous, &mut seed);
                    let unit = Unit {
                        kind: "BLOCK_COMMIT".into(),
                        snapshot: next,
                        normalized_facts: None,
                    };
                    let result = db.lock().unwrap().prepare(&unit);
                    if predecessor_kind == "ONLINE_SCOPE_REVOKED" {
                        assert_eq!(result.unwrap_err().0, "BLOCK_PREDECESSOR_KIND");
                        assert_eq!(durable_bytes(&db.lock().unwrap()), state_before);
                        if reset_kind == 2 {
                            block_after_revoke += 1;
                        }
                    } else {
                        assert!(result.is_ok());
                        let before_apply = durable_bytes(&db.lock().unwrap());
                        let result = db.lock().unwrap().apply_prepared(proposed);
                        assert_eq!(result.unwrap_err().0, "SCOPE_PROOF_REQUIRED");
                        assert_eq!(durable_bytes(&db.lock().unwrap()), before_apply);
                        db.lock().unwrap().discard_prepared().unwrap();
                        expected_prepared = false;
                        if reset_kind == 1 {
                            block_after_reopen += 1;
                        }
                        if reset_kind == 2 {
                            block_after_revoke += 1;
                        }
                    }
                }
                _ => unreachable!(),
            }

            let store = db.lock().unwrap();
            assert_eq!(store.previous(), Some(previous.reference.clone()));
            assert_eq!(
                store.current().map(|snapshot| snapshot.reference),
                expected_current
            );
            assert_eq!(store.prepared().unwrap().is_some(), expected_prepared);
            let journal = store.journal(0, 128).unwrap();
            assert_eq!(journal.len(), expected_journal.len());
            for (actual, (kind, reference)) in journal.iter().zip(&expected_journal) {
                assert_eq!((&actual.kind, &actual.reference), (kind, reference));
            }
            let actual_cursor = store
                .db
                .get(b"online/cursor")
                .unwrap()
                .map(|bytes| serde_json::from_slice::<Cursor>(&bytes).unwrap());
            assert_eq!(actual_cursor, expected_cursor);
            assert_ne!(
                actual_cursor.unwrap().offset as u64,
                previous.reference.journal_seq
            );
        }
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }
    eprintln!(
        "fixed-seed action sequences={} counts={:?} invalid_codes={} reopen_after_three={} block_after_reopen={} block_after_revoke={}",
        distinct_sequences.len(),
        action_counts,
        invalid_codes.len(),
        reopen_after_three,
        block_after_reopen,
        block_after_revoke
    );
    assert!(
        distinct_sequences.len() >= 190,
        "distinct action sequences {}",
        distinct_sequences.len()
    );
    assert!(
        action_counts.iter().all(|count| *count >= 100),
        "action counts {:?}",
        action_counts
    );
    assert!(
        reopen_after_three >= 30,
        "reopen after three BLOCKs {}",
        reopen_after_three
    );
    assert!(
        block_after_reopen >= 30,
        "BLOCK after reopen {}",
        block_after_reopen
    );
    assert!(
        block_after_revoke >= 30,
        "BLOCK after revoke {}",
        block_after_revoke
    );
    assert!(
        invalid_codes.len() >= 12,
        "invalid codes covered {:?}",
        invalid_codes
    );
}
