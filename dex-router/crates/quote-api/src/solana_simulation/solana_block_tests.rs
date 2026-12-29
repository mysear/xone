use super::*;
use xone_domain::{Gap, HistoryGapArchiveRef};

const CHAIN: &str = "solana:localnet";
const TOKEN_A: &str = "11111111111111111111111111111115";
const TOKEN_B: &str = "11111111111111111111111111111116";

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

const OWNER: &str = "http://127.0.0.1:9999";

fn owner_api() -> Api {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.journal.source_urls = vec![OWNER.into()];
    Api::new(config).unwrap()
}

fn banks(count: usize) -> (Snapshot, Snapshot, Vec<Record>) {
    let mut first = archived();
    first.pools[0].token0 = TOKEN_A.into();
    first.pools[0].token1 = TOKEN_B.into();
    first.reference.block.timestamp_ms = now_ms();
    let mut tip = first.clone();
    let mut journal = Vec::new();
    for i in 0..count {
        advance(&mut tip, 1 + i as u64 % 3);
        tip.reference.block.timestamp_ms = first.reference.block.timestamp_ms;
        tip.pools[0].reserve0 = (1_000_001 + i).to_string().parse().unwrap();
        journal.push(Record {
            reference: tip.reference.clone(),
            kind: "BLOCK_COMMIT".into(),
            record_id: hash(&tip.reference).unwrap(),
            payload_hash: hash(&tip.pools).unwrap(),
            pools: tip.pools.clone(),
            normalized_facts: None,
        });
    }
    (first, tip, journal)
}

fn serve(api: &mut Api, tip: Snapshot, journal: Vec<Record>) {
    api.owner_fixture = Some(Arc::new(move |request| {
        let url = request.url();
        if url.path().ends_with("/baseline") {
            return Ok(serde_json::to_vec(&tip).unwrap());
        }
        assert!(url.path().ends_with("/journal"));
        let after: u64 = url
            .query()
            .unwrap()
            .strip_prefix("after=")
            .unwrap()
            .parse()
            .unwrap();
        let page: Vec<_> = journal
            .iter()
            .filter(|r| r.reference.journal_seq > after)
            .take(OWNER_PAGE_SIZE)
            .collect();
        Ok(serde_json::to_vec(&page).unwrap())
    }));
}

#[tokio::test]
async fn solana_owner_http_blocks_quote_only_the_complete_target_bank() {
    for count in [1, 2, 5, OWNER_PAGE_SIZE + 1, OWNER_PAGE_SIZE * 2 + 5] {
        let mut api = owner_api();
        let (first, tip, journal) = banks(count);
        serve(&mut api, first, vec![]);
        api.sync_source(OWNER, CHAIN, None).await.unwrap();
        let initial_graph_version = api.replica.view(CHAIN).unwrap().graph_version;
        serve(&mut api, tip.clone(), journal);
        loop {
            match api.sync_source(OWNER, CHAIN, None).await {
                Ok(()) => break,
                Err(error) if error.0 == "JOURNAL_PAGE_PENDING" => continue,
                Err(error) => panic!("unexpected Solana HTTP sync error {}", error.0),
            }
        }
        let view = api.replica.quote_view(CHAIN).unwrap();
        assert_eq!(view.reference, tip.reference);
        assert_eq!(*view.pools, tip.pools);
        assert_eq!(view.source, tip.source);
        assert_eq!(view.history_gaps, tip.history_gaps);
        assert_eq!(view.history_gap_archive, tip.history_gap_archive);
        if count == 1 {
            assert_eq!(view.graph_version, initial_graph_version);
        }
        assert!(has_versioned_bank(&view));
        let request = serde_json::from_value(json!({
            "chainKey": CHAIN, "kind": "EXACT_IN", "sellToken": TOKEN_A, "buyToken": TOKEN_B,
            "sellAmount": "1000", "slippageBps": 100, "verification": "FAST"
        }))
        .unwrap();
        let quote = api.quote(request).await.unwrap();
        assert_eq!(quote["snapshotRef"], json!(tip.reference));
        assert_eq!(quote["quality"]["source"], tip.source);
    }
}

#[tokio::test]
async fn solana_owner_http_ignores_ordinary_blocks_after_the_baseline_target() {
    let mut api = owner_api();
    let (first, target, mut journal) = banks(1);
    let mut tail = target.clone();
    advance(&mut tail, 1);
    tail.pools[0].reserve0 = "1000009".parse().unwrap();
    journal.push(Record {
        reference: tail.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        record_id: hash(&tail.reference).unwrap(),
        payload_hash: hash(&tail.pools).unwrap(),
        pools: tail.pools.clone(),
        normalized_facts: None,
    });
    serve(&mut api, first.clone(), vec![]);
    api.sync_source(OWNER, CHAIN, None).await.unwrap();
    serve(&mut api, target.clone(), journal);
    api.sync_source(OWNER, CHAIN, None).await.unwrap();
    let view = api.replica.view(CHAIN).unwrap();
    assert_eq!(view.reference, target.reference);
    assert_eq!(view.source, target.source);
    assert!(view.is_valid());
}

#[tokio::test]
async fn solana_owner_http_tail_barrier_reanchors_before_target_install() {
    let mut api = owner_api();
    let (first, target, mut journal) = banks(1);
    let mut barrier = target.clone();
    barrier.reference.journal_seq += 1;
    let barrier_record = Record {
        reference: barrier.reference,
        kind: "ONLINE_SCOPE_REVOKED".into(),
        record_id: String::new(),
        payload_hash: hash(&barrier.pools).unwrap(),
        pools: barrier.pools,
        normalized_facts: None,
    };
    journal.push(barrier_record);
    serve(&mut api, first, vec![]);
    api.sync_source(OWNER, CHAIN, None).await.unwrap();
    serve(&mut api, target.clone(), journal);
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "REANCHOR_REQUIRED"
    );
    assert!(api.replica.view(CHAIN).is_err());
    assert_eq!(
        api.chain_sync[CHAIN]
            .observed_revocation_seq
            .load(Ordering::Acquire),
        target.reference.journal_seq + 1
    );
}

#[tokio::test]
async fn solana_owner_http_barrier_without_blocks_keeps_the_baseline_path() {
    let mut api = owner_api();
    let (first, mut target, _) = banks(0);
    target.reference.journal_seq += 1;
    let barrier = Record {
        reference: target.reference.clone(),
        kind: "ONLINE_SCOPE_REVOKED".into(),
        record_id: String::new(),
        payload_hash: hash(&target.pools).unwrap(),
        pools: target.pools.clone(),
        normalized_facts: None,
    };
    serve(&mut api, first.clone(), vec![]);
    api.sync_source(OWNER, CHAIN, None).await.unwrap();
    serve(&mut api, target, vec![barrier]);
    let result = api.sync_source(OWNER, CHAIN, None).await.unwrap_err();
    assert_eq!(result.0, "REORG_IN_PROGRESS");
    assert!(api.replica.view(CHAIN).is_err());
}

#[tokio::test]
async fn solana_owner_http_negative_matrix_suspends_and_recovers_on_a_new_generation() {
    fn install_owner(api: &mut Api, baseline: Snapshot, records: Vec<Record>) {
        let baseline_bytes = serde_json::to_vec(&baseline).unwrap();
        let records_bytes = serde_json::to_vec(&records).unwrap();
        api.owner_fixture = Some(Arc::new(move |request| {
            if request.url().path().ends_with("/baseline") {
                Ok(baseline_bytes.clone())
            } else {
                Ok(records_bytes.clone())
            }
        }));
    }

    let cases: [(&str, &str, fn(&mut Snapshot, &mut Record)); 11] = [
        (
            "missing sequence",
            "JOURNAL_SEQUENCE_GAP",
            |baseline: &mut Snapshot, record: &mut Record| {
                baseline.reference.journal_seq += 1;
                record.reference.journal_seq += 1;
            },
        ),
        (
            "parent break",
            "BLOCK_CONTINUITY",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.block.parent_hash = "broken-parent".into();
            },
        ),
        (
            "payload hash",
            "PAYLOAD_HASH_MISMATCH",
            |_: &mut Snapshot, record: &mut Record| {
                record.payload_hash = "bad-payload".into();
            },
        ),
        (
            "canonical epoch",
            "BLOCK_CONTINUITY",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.canonical_epoch += 1;
            },
        ),
        (
            "generation",
            "GENERATION_MISMATCH",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.online_generation += 1;
            },
        ),
        (
            "writer",
            "BLOCK_CONTINUITY",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.writer_epoch += 1;
            },
        ),
        (
            "schema",
            "UNKNOWN_SCHEMA",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.schema_version += 1;
            },
        ),
        (
            "scope",
            "SCOPE_HASH_MISMATCH",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.scope_hash = "changed-scope".into();
            },
        ),
        (
            "adapter",
            "BLOCK_CONTINUITY",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.adapter_set_hash = "changed-adapter".into();
            },
        ),
        (
            "owner",
            "OWNER_MISMATCH",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.owner_service = "other-owner".into();
            },
        ),
        (
            "assignment",
            "OWNER_MISMATCH",
            |_: &mut Snapshot, record: &mut Record| {
                record.reference.owner_assignment_version += 1;
            },
        ),
    ];
    for (name, expected, mutate) in cases {
        let mut api = owner_api();
        let (first, target, journal) = banks(1);
        let mut record = journal[0].clone();
        let mut baseline = target.clone();
        mutate(&mut baseline, &mut record);
        install_owner(&mut api, baseline, vec![record]);
        api.replica.install_baseline(first.clone()).unwrap();
        let result = api.sync_source(OWNER, CHAIN, None).await.unwrap_err();
        assert_eq!(result.0, expected, "{name}");
        assert!(api.replica.view(CHAIN).is_err(), "{name}");
        assert_eq!(
            api.replica.last_reference(CHAIN).unwrap().unwrap(),
            first.reference,
            "{name}"
        );
        let mut recovered = target;
        advance(&mut recovered, 1);
        recovered.reference.online_generation += 1;
        recovered.reference.writer_epoch += 1;
        recovered.source = source(1000);
        api.replica.install_baseline(recovered).unwrap();
        assert!(api.replica.view(CHAIN).is_ok(), "{name}");
    }

    for (name, expected, change) in [
        ("source", "SOLANA_BLOCK_SOURCE_MISMATCH", 0),
        ("history gaps", "SOLANA_BLOCK_HISTORY_MISMATCH", 1),
        ("history archive", "SOLANA_BLOCK_HISTORY_MISMATCH", 2),
        ("target content", "SNAPSHOT_CONTENT_CONFLICT", 3),
    ] {
        let mut api = owner_api();
        let (first, target, journal) = banks(1);
        let mut baseline = target.clone();
        let record = journal[0].clone();
        match change {
            0 => baseline.source = first.source.clone(),
            1 => baseline.history_gaps.push(Gap {
                from: 1,
                to: 2,
                reason: "changed".into(),
            }),
            2 => {
                baseline.history_gap_archive = Some(HistoryGapArchiveRef {
                    through: 1,
                    sha256: "b".repeat(64),
                })
            }
            3 => baseline.pools[0].reserve0 = "999999".parse().unwrap(),
            _ => unreachable!(),
        }
        install_owner(&mut api, baseline, vec![record.clone()]);
        api.replica.install_baseline(first.clone()).unwrap();
        let result = api.sync_source(OWNER, CHAIN, None).await.unwrap_err();
        assert_eq!(result.0, expected, "{name}");
        assert!(api.replica.view(CHAIN).is_err(), "{name}");
        assert_eq!(
            api.replica.last_reference(CHAIN).unwrap().unwrap(),
            first.reference,
            "{name}"
        );
        let mut recovered = target;
        advance(&mut recovered, 1);
        recovered.reference.online_generation += 1;
        recovered.reference.writer_epoch += 1;
        recovered.source = source(1001);
        api.replica.install_baseline(recovered).unwrap();
        assert!(api.replica.view(CHAIN).is_ok(), "{name}");
    }

    let mut api = owner_api();
    let (first, target, mut journal) = banks(1);
    let mut barrier = target.clone();
    barrier.reference.journal_seq += 1;
    journal.push(Record {
        reference: barrier.reference,
        kind: "ONLINE_SCOPE_REVOKED".into(),
        record_id: String::new(),
        payload_hash: hash(&barrier.pools).unwrap(),
        pools: barrier.pools,
        normalized_facts: None,
    });
    install_owner(&mut api, target.clone(), journal);
    api.replica.install_baseline(first.clone()).unwrap();
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "REANCHOR_REQUIRED"
    );
    assert!(api.replica.view(CHAIN).is_err());
    assert_eq!(
        api.replica.last_reference(CHAIN).unwrap().unwrap(),
        first.reference
    );

    let mut api = owner_api();
    let (first, target, mut journal) = banks(1);
    let mut old_target = target.clone();
    let mut barrier = target.clone();
    barrier.reference.journal_seq += 1;
    journal.push(Record {
        reference: barrier.reference,
        kind: "ONLINE_SCOPE_REVOKED".into(),
        record_id: String::new(),
        payload_hash: hash(&barrier.pools).unwrap(),
        pools: barrier.pools,
        normalized_facts: None,
    });
    install_owner(&mut api, target, journal);
    api.replica.install_baseline(first.clone()).unwrap();
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "REANCHOR_REQUIRED"
    );
    old_target.reference.journal_seq -= 1;
    install_owner(&mut api, old_target, Vec::new());
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "REANCHOR_REQUIRED"
    );
    assert!(api.replica.view(CHAIN).is_err());
}

#[tokio::test]
async fn solana_owner_http_pending_pages_recheck_the_pinned_bank() {
    let mut api = owner_api();
    let (first, pinned, mut records) = banks(OWNER_PAGE_SIZE * 2 + 5);
    let mut next = pinned.clone();
    advance(&mut next, 1);
    records.push(Record {
        reference: next.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        record_id: hash(&next.reference).unwrap(),
        payload_hash: hash(&next.pools).unwrap(),
        pools: next.pools.clone(),
        normalized_facts: None,
    });
    let baseline = Arc::new(Mutex::new(pinned.clone()));
    let records = Arc::new(Mutex::new(records));
    let baseline_route = baseline.clone();
    let records_route = records.clone();
    api.owner_fixture = Some(Arc::new(move |request| {
        if request.url().path().ends_with("/baseline") {
            return Ok(serde_json::to_vec(&baseline_route.lock().unwrap().clone()).unwrap());
        }
        let after: u64 = request
            .url()
            .query()
            .unwrap()
            .strip_prefix("after=")
            .unwrap()
            .parse()
            .unwrap();
        let page: Vec<_> = records_route
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.reference.journal_seq > after)
            .take(OWNER_PAGE_SIZE)
            .cloned()
            .collect();
        Ok(serde_json::to_vec(&page).unwrap())
    }));
    api.replica.install_baseline(first).unwrap();
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "JOURNAL_PAGE_PENDING"
    );

    let newer = next.clone();
    let pinned_seq = pinned.reference.journal_seq;
    baseline.lock().unwrap().clone_from(&newer);
    records
        .lock()
        .unwrap()
        .iter_mut()
        .find(|record| record.reference.journal_seq == pinned_seq)
        .unwrap()
        .pools[0]
        .reserve0 = "999999".parse().unwrap();
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "SNAPSHOT_CONTENT_CONFLICT"
    );
    assert!(api.replica.view(CHAIN).is_err());
}

#[tokio::test]
async fn solana_owner_http_suspended_views_restore_one_or_three_banks_from_a_full_snapshot() {
    for count in [1, 3] {
        let mut api = owner_api();
        let (first, target, records) = banks(count);
        let baseline = Arc::new(Mutex::new(target.clone()));
        let records = Arc::new(Mutex::new(records));
        let baseline_route = baseline.clone();
        let records_route = records.clone();
        api.owner_fixture = Some(Arc::new(move |request| {
            if request.url().path().ends_with("/baseline") {
                return Ok(serde_json::to_vec(&baseline_route.lock().unwrap().clone()).unwrap());
            }
            let after: u64 = request
                .url()
                .query()
                .unwrap()
                .strip_prefix("after=")
                .unwrap()
                .parse()
                .unwrap();
            let page: Vec<_> = records_route
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.reference.journal_seq > after)
                .take(OWNER_PAGE_SIZE)
                .cloned()
                .collect();
            Ok(serde_json::to_vec(&page).unwrap())
        }));
        api.replica.install_baseline(first.clone()).unwrap();
        records.lock().unwrap()[0].payload_hash = "bad-payload".into();
        assert_eq!(
            api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
            "PAYLOAD_HASH_MISMATCH"
        );
        assert!(api.replica.view(CHAIN).is_err());

        let payload_hash = hash(&records.lock().unwrap()[0].pools).unwrap();
        records.lock().unwrap()[0].payload_hash = payload_hash;
        api.sync_source(OWNER, CHAIN, None).await.unwrap();
        let view = api.replica.view(CHAIN).unwrap();
        assert_eq!(view.reference, target.reference);
        assert_eq!(*view.pools, target.pools);
        assert_eq!(view.source, target.source);
        assert_eq!(view.history_gaps, target.history_gaps);
        assert_eq!(view.history_gap_archive, target.history_gap_archive);
    }
}

#[tokio::test]
async fn solana_owner_http_suspended_view_cannot_restore_a_revoked_snapshot() {
    let mut api = owner_api();
    let (first, target, records) = banks(1);
    let records = Arc::new(Mutex::new(records));
    let records_route = records.clone();
    api.owner_fixture = Some(Arc::new(move |request| {
        if request.url().path().ends_with("/baseline") {
            return Ok(serde_json::to_vec(&target).unwrap());
        }
        let after: u64 = request
            .url()
            .query()
            .unwrap()
            .strip_prefix("after=")
            .unwrap()
            .parse()
            .unwrap();
        let page: Vec<_> = records_route
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.reference.journal_seq > after)
            .take(OWNER_PAGE_SIZE)
            .cloned()
            .collect();
        Ok(serde_json::to_vec(&page).unwrap())
    }));
    api.replica.install_baseline(first).unwrap();
    records.lock().unwrap()[0].payload_hash = "bad-payload".into();
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "PAYLOAD_HASH_MISMATCH"
    );
    let floor = api.chain_sync[CHAIN]
        .observed_revocation_seq
        .load(Ordering::Acquire);
    api.chain_sync[CHAIN]
        .observed_revocation_seq
        .store(floor.max(records.lock().unwrap()[0].reference.journal_seq), Ordering::Release);
    let payload_hash = hash(&records.lock().unwrap()[0].pools).unwrap();
    records.lock().unwrap()[0].payload_hash = payload_hash;
    assert_eq!(
        api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
        "REANCHOR_REQUIRED"
    );
    assert!(api.replica.view(CHAIN).is_err());
}

#[tokio::test]
async fn solana_owner_http_keeps_all_unreached_pinned_snapshots_across_pages() {
    async fn run(conflict: bool) -> Result<()> {
        let mut api = owner_api();
        let (first, tip, journal) = banks(700);
        let mut p1 = first.clone();
        for record in journal.iter().take(500) {
            p1.reference = record.reference.clone();
            p1.pools = record.pools.clone();
            p1.source = source(p1.reference.journal_seq);
        }
        let baseline = Arc::new(Mutex::new(p1));
        let records = Arc::new(Mutex::new(journal));
        let baseline_route = baseline.clone();
        let records_route = records.clone();
        api.owner_fixture = Some(Arc::new(move |request| {
            if request.url().path().ends_with("/baseline") {
                return Ok(serde_json::to_vec(&baseline_route.lock().unwrap().clone()).unwrap());
            }
            let after: u64 = request
                .url()
                .query()
                .unwrap()
                .strip_prefix("after=")
                .unwrap()
                .parse()
                .unwrap();
            let page: Vec<_> = records_route
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.reference.journal_seq > after)
                .take(OWNER_PAGE_SIZE)
                .cloned()
                .collect();
            Ok(serde_json::to_vec(&page).unwrap())
        }));
        api.replica.install_baseline(first).unwrap();
        assert_eq!(
            api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
            "JOURNAL_PAGE_PENDING"
        );

        baseline.lock().unwrap().clone_from(&tip);
        assert_eq!(
            api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
            "JOURNAL_PAGE_PENDING"
        );

        if conflict {
            let mut records = records.lock().unwrap();
            let record = records.get_mut(499).unwrap();
            record.pools[0].reserve0 = "999999".parse().unwrap();
            record.payload_hash = hash(&record.pools).unwrap();
            drop(records);
            assert_eq!(
                api.sync_source(OWNER, CHAIN, None).await.unwrap_err().0,
                "SNAPSHOT_CONTENT_CONFLICT"
            );
            assert!(api.replica.view(CHAIN).is_err());
            return Ok(());
        }

        for _ in 0..4 {
            match api.sync_source(OWNER, CHAIN, None).await {
                Ok(()) => {
                    let view = api.replica.view(CHAIN).unwrap();
                    assert_eq!(view.reference, tip.reference);
                    assert_eq!(*view.pools, tip.pools);
                    return Ok(());
                }
                Err(error) if error.0 == "JOURNAL_PAGE_PENDING" => {}
                Err(error) => return Err(error),
            }
        }
        Err(err("JOURNAL_INCOMPLETE_TAIL"))
    }

    run(true).await.unwrap();
    run(false).await.unwrap();
}

#[tokio::test]
async fn solana_owner_http_strict_head_budget() {
    let mut api = owner_api();
    let timeout = api.config.config.journal.request_timeout_ms;
    let head = format!("{OWNER}/internal/chains/{CHAIN}/quote-head");
    let deadline = || Instant::now() + Duration::from_millis(timeout + 5_000);
    for (endpoint, expected) in [
        (StateEndpoint::OwnerHead(OWNER, deadline()), Some(timeout)),
        (StateEndpoint::OwnerHead(OWNER, Instant::now()), None),
        (StateEndpoint::OwnerBaseline(OWNER, Some(deadline())), None),
        (StateEndpoint::Owner(OWNER), None),
    ] {
        api.owner_fixture = Some(Arc::new(move |request| {
            let budget = request.headers().get("x-xone-head-budget-ms");
            assert_eq!(
                budget.map(|h| h.to_str().unwrap().to_owned()),
                expected.map(|ms| ms.to_string())
            );
            Ok(vec![])
        }));
        api.fetch_raw_limited(endpoint, &head, 4096).await.unwrap();
    }
}

#[tokio::test]
async fn http_solana_block_without_per_bank_metadata_uses_baseline_evidence() {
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
    let target = bank.clone();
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
    result.unwrap();
    let view = api.replica.view(CHAIN).unwrap();
    assert!(!Arc::ptr_eq(&previous, &view));
    assert_eq!(view.reference, target.reference);
    assert_eq!(*view.pools, target.pools);
    assert_eq!(view.source, target.source);
    assert_eq!(view.history_gaps, target.history_gaps);
    assert_eq!(view.history_gap_archive, target.history_gap_archive);
}
