use super::*;
use crate::stream::{
    AccountUpdate, BankAnchor, BankId, CapturedFrame, CommittedBank, RawFrame, SourceSession,
    WalCursor,
};
use xone_kafka_transport::Cursor;

fn bank_hash(slot: u64) -> String {
    bs58::encode([slot as u8; 32]).into_string()
}

fn evidence(slot: u64, wal: u64) -> String {
    json!({
        "version": 1, "kind": "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK",
        "source_id": "self-hosted", "session_id": "blocks",
        "proto_commit": crate::stream::PROJECTION_SCHEMA_COMMIT,
        "bank_id": slot + 100, "wal_generation": 1, "wal_cursor": wal,
        "wal_record_sha256": format!("{wal:064x}"), "manifest_sha256": format!("{slot:064x}"),
        "manifest_bytes": 100, "catalog_revision": 1, "catalog_identity": "c".repeat(64)
    })
    .to_string()
}

#[test]
fn kafka_offset_and_bank_receipt_are_independent() {
    let (cfg, path) = scope_tests::normal_yellowstone_config("block-cursors");
    let chain = &cfg.config.chains[0];
    let db = Arc::new(Mutex::new(
        Store::open(&path, &chain.owner_service, chain.assignment_version).unwrap(),
    ));
    let mut snapshot = crate::owner_baseline::snapshot(now_ms());
    for (seq, kind, wal, offset) in [
        (1, "ONLINE_BASELINE_COMMIT", 7, 3),
        (2, "BLOCK_COMMIT", 14, 8),
    ] {
        let slot = 99 + seq;
        snapshot.reference.journal_seq = seq;
        snapshot.reference.block.number_or_slot = slot;
        snapshot.reference.block.hash = bank_hash(slot);
        snapshot.reference.block.parent_hash = bank_hash(slot - 1);
        snapshot.source = evidence(slot, wal);
        let unit = Unit {
            kind: kind.into(),
            snapshot: snapshot.clone(),
            normalized_facts: None,
        };
        let cursor = Cursor {
            topic: "test.rust-solana-blocks".into(),
            partition: 0,
            offset,
        };
        crate::owner_scope::prepare_test_scope(
            db.clone(),
            &unit,
            &Cursor {
                offset: wal as i64,
                ..cursor.clone()
            },
        )
        .unwrap();
        let mut store = db.lock().unwrap();
        store.apply_prepared(cursor.clone()).unwrap();
        assert_eq!(
            store.bootstrap_head().unwrap(),
            (snapshot.reference.clone(), cursor)
        );
        assert_eq!(store.committed_wal().unwrap().cursor.sequence, wal);
    }
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

// Use the same archived accounts and catalog as the scope race harness.
// Feed verified Banks directly so the real controller runs without a port.
struct Banks {
    parser: Parser,
    chain: Chain,
    identity: String,
    path: std::path::PathBuf,
}

impl Banks {
    fn new(
        label: &str,
        enabled: bool,
        configure: impl FnOnce(&mut ConfigSnapshot, &Chain),
    ) -> Self {
        let (mut cfg, path) = scope_tests::normal_yellowstone_config(label);
        let (chain, _) = crate::owner_baseline::normal_bank::archive();
        cfg.config.chains = vec![chain.clone()];
        cfg.config.service.solana_block_commits = enabled;
        cfg.config.startup.max_baseline_age_ms = 60_000;
        let stream = cfg.config.yellowstone.get_mut(&chain.key).unwrap();
        stream.catalog_file = path.join("catalog.json").to_string_lossy().into();
        stream.manifest_directory = path.join("manifests").to_string_lossy().into();
        std::fs::create_dir_all(&stream.manifest_directory).unwrap();
        let catalog = crate::bank_manifest::AdmittedCatalog {
            capture_execution_accounts: false,
            version: 1,
            revision: 1,
            chain_key: chain.key.clone(),
            genesis_hash: chain.genesis_hash.clone(),
            pools: chain.pools.clone(),
        };
        std::fs::write(&stream.catalog_file, serde_json::to_vec(&catalog).unwrap()).unwrap();
        configure(&mut cfg, &chain);
        Self {
            parser: Parser::new(cfg).unwrap(),
            chain,
            identity: catalog.identity().unwrap(),
            path,
        }
    }

    fn store(&self) -> std::sync::MutexGuard<'_, Store> {
        self.parser.stores[&self.chain.key].lock().unwrap()
    }

    fn durable_cursor(&self) -> Cursor {
        let bytes = self.store().db.get(b"online/cursor").unwrap().unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn bank(&self, slot: u64, parent: u64) -> (Snapshot, scope_runtime::VerifiedScope) {
        let (_, accounts) = crate::owner_baseline::normal_bank::archive();
        let id = BankId {
            slot,
            bank_id: slot + 100,
        };
        let bank = CommittedBank {
            bank: id.clone(),
            blockhash: bank_hash(slot),
            block_height: None,
            block_time: None,
            parent: BankAnchor {
                bank: BankId {
                    slot: parent,
                    bank_id: parent + 100,
                },
                blockhash: bank_hash(parent),
            },
            accounts: accounts
                .into_iter()
                .map(|(address, a)| {
                    let pubkey = crate::bank_manifest::key(&address).unwrap();
                    (
                        pubkey,
                        Arc::new(AccountUpdate {
                            bank: id.clone(),
                            pubkey,
                            owner: crate::bank_manifest::key(&a.owner).unwrap(),
                            lamports: 1,
                            executable: false,
                            rent_epoch: 0,
                            write_version: slot,
                            is_startup: false,
                            txn_signature: None,
                            data: a.data,
                        }),
                    )
                })
                .collect(),
            account_versions: BTreeMap::new(),
            transactions: BTreeMap::new(),
        };
        let wal = (slot - 99) * 7;
        let timestamp_ms = now_ms();
        let receipt = CapturedFrame {
            cursor: WalCursor {
                sequence: wal,
                record_sha256: format!("{wal:064x}"),
            },
            wal_generation: 1,
            frame: RawFrame {
                source: SourceSession {
                    source_id: "self-hosted".into(),
                    session_id: "blocks".into(),
                },
                sequence: wal,
                receive_timestamp_ms: timestamp_ms,
                protobuf: vec![1, 2, 3],
            },
        };
        let mut proof: StreamEvidence = serde_json::from_str(&evidence(slot, wal)).unwrap();
        proof.catalog_identity.clone_from(&self.identity);
        let source = serde_json::to_string(&proof).unwrap();
        let material = ScopeMaterial {
            chain: self.chain.clone(),
            bank: Arc::new(bank),
            receipt,
            timestamp_ms,
            source: source.clone(),
            intermediate_parents: vec![],
            parent_account_state: None,
            session_payload_bytes: None,
        };
        let (mut snapshot, verified) = self.parser.verified_scope(&self.chain, material).unwrap();
        snapshot.source = source;
        (snapshot, verified)
    }

    async fn commit(
        &self,
        slot: u64,
        parent: u64,
        gaps: &[Gap],
        startup: bool,
    ) -> Result<Snapshot> {
        let (mut snapshot, verified) = self.bank(slot, parent);
        snapshot.history_gaps = gaps.to_vec();
        self.parser
            .commit_snapshot(&self.chain, snapshot, startup, Some(verified))
            .await?;
        let db = self.store();
        let visible = db.current().unwrap();
        assert_eq!(db.persisted_snapshot().unwrap().as_ref(), Some(&visible));
        assert_eq!(db.previous().as_ref(), Some(&visible.reference));
        assert!(db.prepared().unwrap().is_none());
        db.settled_scope(&visible.reference).unwrap();
        let proof = db.committed_wal().unwrap();
        assert_eq!(proof.bank.slot, slot);
        assert_eq!(proof.cursor.sequence, (slot - 99) * 7);
        let records = db.journal(visible.reference.journal_seq - 1, 1).unwrap();
        assert_eq!(records[0].reference, visible.reference);
        assert_eq!(records[0].pools, visible.pools);
        assert!(records[0].normalized_facts.is_none());
        Ok(visible)
    }

    fn assert_tail(&self, kind: &str, sequence: u64, generation: u64) {
        let db = self.store();
        let records = db.journal(0, 64).unwrap();
        let tail = records.last().unwrap();
        assert_eq!(tail.reference.journal_seq, sequence);
        assert_eq!(tail.kind, kind);
        assert_eq!(tail.reference.online_generation, generation);
        assert_eq!(db.previous().as_ref(), Some(&tail.reference));
    }

    async fn close(self) {
        self.parser.close().await;
        drop(self.parser);
        std::fs::remove_dir_all(self.path).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kafka_cursor_gaps_survive_replay_then_local_baseline_resets_position() {
    let banks = Banks::new("block-cursor-replay", true, |_, _| {});
    // Physical positions include chunks and transaction control records.
    // The Bank WAL advances by seven frames per Bank in this fixture.
    for (seq, offset) in [(1, 3), (2, 8), (3, 12), (4, 19)] {
        let (mut snapshot, _) = banks.bank(99 + seq, 98 + seq);
        snapshot.reference.journal_seq = seq;
        let kind = if seq == 1 {
            "ONLINE_BASELINE_COMMIT"
        } else {
            "BLOCK_COMMIT"
        };
        let row = xone_kafka_transport::TailMatch {
            unit: Unit {
                kind: kind.into(),
                snapshot: snapshot.clone(),
                normalized_facts: None,
            },
            cursor: Cursor {
                topic: "test.rust-solana-blocks".into(),
                partition: 0,
                offset,
            },
            position: None,
        };
        let wal = 7 * seq;
        crate::owner_scope::prepare_test_scope(
            banks.parser.stores[&banks.chain.key].clone(),
            &row.unit,
            &Cursor {
                offset: wal as i64,
                ..row.cursor.clone()
            },
        )
        .unwrap();
        if seq == 4 {
            // The broker and projection advanced, but the local batch did not.
            banks.store().reopen().unwrap();
            assert_eq!(banks.durable_cursor().offset, 12);
            assert_eq!(banks.store().previous().unwrap().journal_seq, 3);
            assert_eq!(
                banks.store().prepared().unwrap().unwrap().snapshot,
                snapshot
            );
            assert!(banks.store().current().is_none());
        }
        banks.store().apply_prepared(row.cursor.clone()).unwrap();
        assert_eq!(banks.durable_cursor(), row.cursor);
        assert_eq!(
            banks
                .store()
                .recover_committed_wal()
                .unwrap()
                .cursor
                .sequence,
            wal
        );
        assert_eq!(banks.store().persisted_snapshot().unwrap(), Some(snapshot));
        assert!(banks.store().prepared().unwrap().is_none());
        assert_eq!(banks.store().current().is_some(), seq != 4);
        banks.assert_tail(kind, seq, 1);
    }
    // A second open after the atomic apply has no pending unit to replay.
    banks.store().reopen().unwrap();
    assert!(banks.store().prepared().unwrap().is_none());
    assert_eq!(banks.durable_cursor().offset, 19);
    banks.commit(104, 103, &[], false).await.unwrap();
    banks.assert_tail("ONLINE_BASELINE_COMMIT", 5, 2);
    assert_eq!(
        banks.durable_cursor(),
        Cursor {
            topic: format!("local-owner/{}", banks.chain.key),
            partition: 0,
            offset: 5,
        }
    );
    banks.commit(105, 104, &[], false).await.unwrap();
    banks.assert_tail("BLOCK_COMMIT", 6, 2);
    assert_eq!(banks.durable_cursor().offset, 6);
    assert_eq!(banks.store().committed_wal().unwrap().cursor.sequence, 42);
    banks.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuous_banks_gaps_parent_changes_and_revocation() {
    let banks = Banks::new("block-live", true, |_, _| {});
    let first = banks.commit(100, 99, &[], true).await.unwrap();
    banks.assert_tail("ONLINE_BASELINE_COMMIT", 1, 1);
    let mut last = first;
    for (seq, slot) in [(2, 101), (3, 103), (4, 104)] {
        let next = banks
            .commit(slot, last.reference.block.number_or_slot, &[], false)
            .await
            .unwrap();
        banks.assert_tail("BLOCK_COMMIT", seq, 1);
        assert_ne!(next.source, last.source);
        assert_eq!(next.reference.writer_epoch, last.reference.writer_epoch);
        assert_eq!(next.reference.block.parent_hash, last.reference.block.hash);
        last = next;
    }
    // Exact deduplication must not consume a sequence or renew the generation.
    banks.commit(104, 103, &[], false).await.unwrap();
    banks.assert_tail("BLOCK_COMMIT", 4, 1);
    let gaps = [Gap {
        from: 2,
        to: 12,
        reason: "HEAD_FIRST".into(),
    }];
    banks.commit(105, 104, &gaps, false).await.unwrap();
    banks.assert_tail("ONLINE_BASELINE_COMMIT", 5, 2);
    banks.commit(106, 105, &gaps, false).await.unwrap();
    banks.assert_tail("BLOCK_COMMIT", 6, 2);
    banks.commit(108, 107, &gaps, false).await.unwrap();
    banks.assert_tail("ONLINE_BASELINE_COMMIT", 7, 3);
    banks.commit(109, 108, &gaps, false).await.unwrap();
    banks.assert_tail("BLOCK_COMMIT", 8, 3);
    banks.parser.revoke_scope(&banks.chain).await.unwrap();
    banks.assert_tail("ONLINE_SCOPE_REVOKED", 9, 3);
    assert!(banks.store().current().is_none());
    banks.commit(110, 109, &gaps, false).await.unwrap();
    banks.assert_tail("ONLINE_BASELINE_COMMIT", 10, 4);
    banks.commit(111, 110, &gaps, false).await.unwrap();
    banks.assert_tail("BLOCK_COMMIT", 11, 4);
    banks.store().mark_uncertain();
    banks.commit(112, 111, &gaps, false).await.unwrap();
    banks.assert_tail("ONLINE_BASELINE_COMMIT", 12, 5);
    banks.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabled_preserves_baseline_payload_and_local_cursor() {
    let banks = Banks::new("block-off", false, |_, _| {});
    for seq in 1..=4 {
        let slot = 99 + seq;
        let (snapshot, verified) = banks.bank(slot, slot - 1);
        let mut expected = snapshot.clone();
        expected.reference.online_generation = seq;
        expected.reference.journal_seq = seq;
        banks
            .parser
            .commit_snapshot(&banks.chain, snapshot, seq == 1, Some(verified))
            .await
            .unwrap();
        banks.assert_tail("ONLINE_BASELINE_COMMIT", seq, seq);
        let db = banks.store();
        assert_eq!(db.bootstrap_head().unwrap().1.offset, seq as i64);
        assert_eq!(
            db.db.get(b"online/current").unwrap().unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        db.settled_scope(&expected.reference).unwrap();
    }
    banks.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_reopen_between_prepare_and_apply_keeps_old_tip_hidden() {
    let banks = Banks::new("block-interrupt", true, |_, _| {});
    let old = banks.commit(100, 99, &[], false).await.unwrap();
    let db = banks.parser.stores[&banks.chain.key].clone();
    let prepared = Arc::new(Mutex::new(None));
    let captured = prepared.clone();
    *banks.parser.publish_test_gate.lock().unwrap() = Some(Arc::new(move |stage| {
        if stage == "prepare" {
            let mut store = db.lock().unwrap();
            *captured.lock().unwrap() = Some(store.prepared().unwrap().unwrap());
            store.mark_uncertain();
        }
        Box::pin(async {})
    }));
    assert!(banks.commit(101, 100, &[], false).await.is_err());
    *banks.parser.publish_test_gate.lock().unwrap() = None;
    let pending = prepared.lock().unwrap().take().unwrap();
    assert_eq!(pending.kind, "BLOCK_COMMIT");
    assert_eq!(pending.snapshot.reference.journal_seq, 2);
    {
        let db = banks.store();
        assert!(db.prepared().unwrap().is_none());
        assert!(db.current().is_none());
        assert_eq!(db.persisted_snapshot().unwrap(), Some(old));
        assert_eq!(db.journal(0, 10).unwrap().len(), 1);
    }
    banks.commit(101, 100, &[], false).await.unwrap();
    banks.assert_tail("ONLINE_BASELINE_COMMIT", 2, 2);
    banks.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delivery_failures_reopen_without_granting_visibility_or_retrying_in_place() {
    for (failure, error, committed) in [
        ("callback", Some("LEASE_EXPIRED_OR_FENCED"), false),
        (
            "unknown_aborted",
            Some("KAFKA_COMMIT_OUTCOME_UNKNOWN"),
            false,
        ),
        (
            "unknown_committed",
            Some("KAFKA_COMMIT_OUTCOME_UNKNOWN"),
            true,
        ),
        ("projection", Some("CONTROL_BLOCK_CAS_CONFLICT"), true),
        ("timeout", Some("CONTROL_DEADLINE"), true),
        ("before_apply", None, true),
    ] {
        let banks = Banks::new(failure, true, |_, _| {});
        let baseline = banks.commit(100, 99, &[], false).await.unwrap();
        let (mut bank, _) = banks.bank(101, 100);
        block_commit::stamp(&mut bank, &baseline.reference).unwrap();
        let unit = Unit {
            kind: "BLOCK_COMMIT".into(),
            snapshot: bank.clone(),
            normalized_facts: None,
        };
        let cursor = Cursor {
            topic: format!("local-owner/{}", banks.chain.key),
            partition: 0,
            offset: 14,
        };
        crate::owner_scope::prepare_test_scope(
            banks.parser.stores[&banks.chain.key].clone(),
            &unit,
            &cursor,
        )
        .unwrap();
        let result = Writer::test_block_delivery(&baseline, unit, cursor.clone(), failure).await;
        assert_eq!(result.err().map(|e| e.0).as_deref(), error);
        {
            let mut db = banks.store();
            assert_eq!(db.journal(0, 8).unwrap().len(), 1);
            db.mark_uncertain();
            assert!(db.current().is_none());
            db.reopen().unwrap();
            assert_eq!(db.persisted_snapshot().unwrap().as_ref(), Some(&baseline));
            assert!(db.current().is_none());
            assert_eq!(db.prepared().unwrap().unwrap().snapshot, bank);
            // The two unknown cases have identical caller errors. Only the
            // independently observed committed tail decides apply vs discard.
            if committed {
                db.apply_prepared(cursor).unwrap();
                assert_eq!(db.persisted_snapshot().unwrap(), Some(bank));
            } else {
                db.discard_prepared().unwrap();
                assert_eq!(db.persisted_snapshot().unwrap(), Some(baseline));
            }
            assert!(db.current().is_none());
            assert!(db.prepared().unwrap().is_none());
        }
        if committed {
            banks.assert_tail("BLOCK_COMMIT", 2, 1);
        } else {
            banks.assert_tail("ONLINE_BASELINE_COMMIT", 1, 1);
        }
        banks.commit(102, 101, &[], false).await.unwrap();
        banks.assert_tail("ONLINE_BASELINE_COMMIT", if committed { 3 } else { 2 }, 2);
        banks.close().await;
    }
}

#[path = "service_block_commit_authority_tests.rs"]
mod authority;
