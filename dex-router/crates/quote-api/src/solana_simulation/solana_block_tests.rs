use super::*;
use xone_domain::{Gap, HistoryGapArchiveRef};

const CHAIN: &str = "solana:localnet";

fn replica() -> Replica {
    Replica::new(vec![(CHAIN.into(), "chain-parser-rust".into(), 1)])
}

fn source(bank_id: u64) -> String {
    json!({"kind":"YELLOWSTONE_INDEPENDENT_VERSIONED_BANK","bank_id":bank_id}).to_string()
}

fn baseline() -> Snapshot {
    let mut snapshot: Snapshot = serde_json::from_str(include_str!(
        "../../../../test/fixtures/solana/baseline.json"
    ))
    .unwrap();
    snapshot.reference.block.timestamp_ms = 1_700_000_000_000;
    snapshot.source = source(1);
    snapshot
}

fn archived() -> Snapshot {
    let mut snapshot = baseline();
    snapshot.history_gap_archive = Some(HistoryGapArchiveRef {
        through: 128,
        sha256: "a".repeat(64),
    });
    snapshot.history_gaps.push(Gap {
        from: 799_990,
        to: 799_999,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    });
    snapshot
}

fn advance(snapshot: &mut Snapshot, delta: u64) {
    let reference = &mut snapshot.reference;
    reference.journal_seq += 1;
    let block = &mut reference.block;
    block.number_or_slot += delta;
    block.timestamp_ms += delta * 400;
    block.parent_hash =
        std::mem::replace(&mut block.hash, format!("bank-{}", block.number_or_slot));
    snapshot.source = source(reference.journal_seq);
}

fn apply(replica: &Replica, kind: &str, snapshot: &Snapshot) -> Result<()> {
    apply_kafka_unit(
        replica,
        CHAIN,
        Unit {
            kind: kind.into(),
            snapshot: snapshot.clone(),
            normalized_facts: None,
        },
    )
}

#[test]
fn kafka_solana_blocks_publish_latest_bank_source() {
    let replica = replica();
    let mut snapshot = baseline();
    apply(&replica, "ONLINE_BASELINE_COMMIT", &snapshot).unwrap();
    for _ in 0..2 {
        advance(&mut snapshot, 1);
        apply(&replica, "BLOCK_COMMIT", &snapshot).unwrap();
    }
    let view = replica.view(CHAIN).unwrap();
    assert_eq!(view.reference, snapshot.reference);
    assert_eq!(view.source, snapshot.source);
}

#[test]
fn kafka_solana_blocks_match_fresh_baselines_across_slot_jumps() {
    let incremental = replica();
    let mut snapshot = archived();
    apply(&incremental, "ONLINE_BASELINE_COMMIT", &snapshot).unwrap();
    for delta in [2, 5, 1, 8, 3] {
        let prior = incremental.view(CHAIN).unwrap();
        let prior_source = prior.source.clone();
        advance(&mut snapshot, delta);
        snapshot.source = source(10u64.pow(snapshot.reference.journal_seq as u32));
        snapshot.pools[0].reserve0 = snapshot
            .reference
            .block
            .number_or_slot
            .to_string()
            .parse()
            .unwrap();
        apply(&incremental, "BLOCK_COMMIT", &snapshot).unwrap();
        assert_eq!(prior.source, prior_source);
        let current = incremental.quote_view(CHAIN).unwrap();
        assert_ne!(current.view_id, prior.view_id);
        assert_ne!(current.source, prior.source);
        drop(prior);
        let full = replica();
        full.install_baseline(snapshot.clone()).unwrap();
        let expected = full.quote_view(CHAIN).unwrap();
        assert_eq!(current.reference, expected.reference);
        assert_eq!(current.source, expected.source);
        assert_eq!(current.history_gaps, expected.history_gaps);
        assert_eq!(current.history_gap_archive, expected.history_gap_archive);
        assert_eq!(current.pools, expected.pools);
        assert_eq!(current.graph.chain_key, expected.graph.chain_key);
        assert_eq!(current.graph.adjacency, expected.graph.adjacency);
        assert_eq!(current.graph.excluded_pools, expected.graph.excluded_pools);
        assert_eq!(current.graph_version, expected.graph_version);
        assert_eq!(current.view_id, expected.view_id);
        assert_eq!(current.policy(), expected.policy());
        assert_eq!(current.is_valid(), expected.is_valid());
        assert_eq!(
            json!(current.protocol_views),
            json!(expected.protocol_views)
        );
        assert!(current.protocol_views.values().all(|view| view.is_valid()));
        assert_eq!(
            incremental.quote_view_stats(CHAIN).unwrap(),
            full.quote_view_stats(CHAIN).unwrap()
        );
        apply(&incremental, "BLOCK_COMMIT", &snapshot).unwrap();
        assert!(Arc::ptr_eq(&current, &incremental.view(CHAIN).unwrap()));
    }
}

#[test]
fn kafka_solana_blocks_reject_history_changes_without_replacing_view() {
    for initial in [baseline(), archived()] {
        let replica = replica();
        apply(&replica, "ONLINE_BASELINE_COMMIT", &initial).unwrap();
        let previous = replica.view(CHAIN).unwrap();
        let mut next = initial;
        advance(&mut next, 2);
        let check = |invalid: &Snapshot| {
            assert_eq!(
                apply(&replica, "BLOCK_COMMIT", invalid).unwrap_err().0,
                "SOLANA_BLOCK_HISTORY_MISMATCH"
            );
            assert!(Arc::ptr_eq(&previous, &replica.view(CHAIN).unwrap()));
        };
        let mut changed = next.clone();
        if let Some(gap) = changed.history_gaps.first_mut() {
            gap.reason = "changed".into();
        } else {
            changed.history_gaps = archived().history_gaps;
        }
        check(&changed);
        let mut changed = next.clone();
        if let Some(archive) = changed.history_gap_archive.as_mut() {
            archive.sha256 = "b".repeat(64);
            check(&changed);
            changed.history_gap_archive = None;
        } else {
            changed.history_gap_archive = archived().history_gap_archive;
        }
        check(&changed);
        apply(&replica, "BLOCK_COMMIT", &next).unwrap();
        let committed = replica.view(CHAIN).unwrap();
        assert_eq!(
            apply(&replica, "BLOCK_COMMIT", &changed).unwrap_err().0,
            "SOLANA_BLOCK_HISTORY_MISMATCH"
        );
        assert!(Arc::ptr_eq(&committed, &replica.view(CHAIN).unwrap()));
    }
}

#[test]
fn kafka_solana_blocks_require_an_unchanged_writer_and_fresh_source() {
    let replica = replica();
    let mut snapshot = baseline();
    apply(&replica, "ONLINE_BASELINE_COMMIT", &snapshot).unwrap();
    let previous = replica.view(CHAIN).unwrap();
    advance(&mut snapshot, 3);
    let with_facts = Unit {
        kind: "BLOCK_COMMIT".into(),
        snapshot: snapshot.clone(),
        normalized_facts: Some(xone_domain::facts::FactBatch {
            schema_version: 1,
            decoder_version: "unexpected".into(),
            blocks: Vec::new(),
            reverted_blocks: Vec::new(),
        }),
    };
    assert_eq!(
        apply_kafka_unit(&replica, CHAIN, with_facts).unwrap_err().0,
        "SOLANA_BLOCK_FACTS_UNEXPECTED"
    );
    let mut changed = snapshot.clone();
    changed.reference.writer_epoch += 1;
    assert_eq!(
        apply(&replica, "BLOCK_COMMIT", &changed).unwrap_err().0,
        "BLOCK_CONTINUITY"
    );
    for invalid in [String::new(), previous.source.clone()] {
        let mut changed = snapshot.clone();
        changed.source = invalid;
        assert_eq!(
            apply(&replica, "BLOCK_COMMIT", &changed).unwrap_err().0,
            "SOLANA_BLOCK_SOURCE_MISMATCH"
        );
    }
    assert_eq!(
        replica
            .apply_journal(
                "BLOCK_COMMIT".into(),
                snapshot.reference.clone(),
                snapshot.pools.clone(),
                None
            )
            .unwrap_err()
            .0,
        "SOLANA_BLOCK_SNAPSHOT_REQUIRED"
    );
    assert!(Arc::ptr_eq(&previous, &replica.view(CHAIN).unwrap()));
    apply(&replica, "BLOCK_COMMIT", &snapshot).unwrap();
    snapshot.source = previous.source.clone();
    assert_eq!(
        apply(&replica, "BLOCK_COMMIT", &snapshot).unwrap_err().0,
        "SOLANA_BLOCK_SOURCE_MISMATCH"
    );
    assert!(replica.view(CHAIN).is_ok());
}

#[test]
fn kafka_solana_block_source_change_does_not_hide_a_duplicate_conflict() {
    let replica = replica();
    let mut snapshot = baseline();
    apply(&replica, "ONLINE_BASELINE_COMMIT", &snapshot).unwrap();
    advance(&mut snapshot, 2);
    apply(&replica, "BLOCK_COMMIT", &snapshot).unwrap();
    let prior = replica.view(CHAIN).unwrap();
    snapshot.reference.block.hash = "conflicting-bank".into();
    snapshot.source = source(999);
    assert_eq!(
        apply(&replica, "BLOCK_COMMIT", &snapshot).unwrap_err().0,
        "DUPLICATE_CONTENT_CONFLICT"
    );
    assert!(!prior.is_valid());
    assert!(replica.view(CHAIN).is_err());
}

#[test]
fn kafka_solana_block_simulation_binds_proof_to_the_new_bank() {
    let replica = replica();
    let mut snapshot = baseline();
    apply(&replica, "ONLINE_BASELINE_COMMIT", &snapshot).unwrap();
    let previous_source = serde_json::from_str(&snapshot.source).unwrap();
    advance(&mut snapshot, 3);
    apply(&replica, "BLOCK_COMMIT", &snapshot).unwrap();
    let view = replica.view(CHAIN).unwrap();
    assert!(has_versioned_bank(&view));
    let pool = snapshot.pools[0].clone();
    let block = &snapshot.reference.block;
    let capture = xone_execution_preparation::AccountSnapshot {
        schema_version: 1,
        chain_key: CHAIN.into(),
        genesis_hash: "genesis".into(),
        observed_slot: block.number_or_slot,
        accounts: BTreeMap::from([(
            pool.pool_id.clone(),
            json!({
                "owner":"owner","lamports":1,"executable":false,"rentEpoch":0,"data":["AQ==","base64"]
            }),
        )]),
    };
    let prepared = Prepared {
        view,
        context: Context {
            chain_key: CHAIN.into(),
            caller: String::new(),
            recipient: String::new(),
            sell_token: pool.token0.clone(),
            buy_token: pool.token1.clone(),
            slippage_bps: 100,
            deadline_ms: u64::MAX,
        },
        pool: pool.clone(),
        route: vec![pool.clone()],
        result: json!({"finalizedBlocks":{"accounts":{"slot":block.number_or_slot,"blockhash":block.hash}}}),
        evidence: None,
        accounts: None,
        account_bytes: 0,
    };
    let required = BTreeSet::from([pool.pool_id.clone()]);
    let view_source = serde_json::from_str(&prepared.view.source).unwrap();
    let check = |source| {
        let proof = VersionedBankProof {
            version: 1,
            snapshot_ref: snapshot.reference.clone(),
            source,
            accounts: BTreeMap::from([(
                pool.pool_id.clone(),
                BankAccountVersion {
                    write_slot: block.number_or_slot,
                    write_bank_id: 2,
                    write_version: 1,
                    account_sha256: hash(&("owner", 1u64, false, 0u64, "AQ==")).unwrap(),
                },
            )]),
        };
        verify_bank_proof(&prepared, &capture, &view_source, &required, proof)
    };
    let expected = serde_json::from_str::<Value>(&snapshot.source).unwrap();
    assert_eq!(check(expected.clone()).unwrap().proof["source"], expected);
    assert_eq!(
        check(previous_source).err().unwrap().0,
        "SBF_VERSIONED_BANK_MISMATCH"
    );
}

#[tokio::test]
async fn http_solana_block_without_per_bank_metadata_is_rejected() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}", listener.local_addr().unwrap());
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.journal.source_urls = vec![source.clone()];
    let api = Api::new(config).unwrap();
    let mut bank = baseline();
    bank.reference.block.timestamp_ms = now_ms().saturating_sub(1000);
    api.replica.install_baseline(bank.clone()).unwrap();
    let previous = api.replica.view(CHAIN).unwrap();
    advance(&mut bank, 2);
    let record = Record {
        reference: bank.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        record_id: hash(&bank.reference).unwrap(),
        payload_hash: hash(&bank.pools).unwrap(),
        pools: bank.pools.clone(),
        normalized_facts: None,
    };
    let routes = Router::new()
        .route(
            "/internal/chains/solana:localnet/baseline",
            get(move || std::future::ready(Json(bank.clone()))),
        )
        .route(
            "/internal/chains/solana:localnet/journal",
            get(move || std::future::ready(Json(vec![record.clone()]))),
        );
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let result = api.sync_source(&source, CHAIN, None).await;
    server.abort();
    assert_eq!(result.unwrap_err().0, "SOLANA_BLOCK_SNAPSHOT_REQUIRED");
    assert!(Arc::ptr_eq(&previous, &api.replica.view(CHAIN).unwrap()));
}
