#[path = "support/owner_baseline.rs"]
mod owner_baseline;

use std::sync::{Arc, Mutex};
use xone_solana_ingest::{history_queue::*, store::Store};
static NEXT_HISTORY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn fixture(limit: HistoryLimits) -> (std::path::PathBuf, Arc<Mutex<Store>>, HistoryQueue) {
    let path = std::env::temp_dir().join(format!(
        "xone-history-{}-{}-{}",
        std::process::id(),
        NEXT_HISTORY.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let db = Arc::new(Mutex::new(
        Store::open(&path, "chain-parser-rust", 1).unwrap(),
    ));
    let registration = HistoryRegistration::new(
        "solana:localnet",
        "localnet",
        "http://127.0.0.1:1",
        true,
        limit,
    )
    .unwrap();
    let queue = HistoryQueue::open(db.clone(), registration).unwrap();
    (path, db, queue)
}
fn baseline(
    db: &Mutex<Store>,
    generation: u64,
    epoch: u64,
    scope: &str,
    head: u64,
    gaps: Vec<xone_domain::Gap>,
) {
    let mut s = owner_baseline::snapshot(1_000);
    s.reference.online_generation = generation;
    s.reference.journal_seq = generation;
    s.reference.canonical_epoch = epoch;
    s.reference.block.number_or_slot = head;
    if scope == "scope-b" {
        s.pools[0].pool_id = bs58::encode([21; 32]).into_string();
    }
    s.reference.scope_hash = xone_domain::scope_hash(&s.pools).unwrap();
    s.history_gaps = gaps;
    db.lock().unwrap().publish_baseline(s).unwrap();
}
#[test]
fn rate_limit_headers_do_not_compound_the_queue_transport_backoff() {
    let limits = HistoryLimits::default();
    let (path, db, queue) = fixture(limits.clone());
    baseline(
        &db,
        1,
        1,
        "scope-a",
        100,
        vec![xone_domain::Gap {
            from: 1,
            to: 99,
            reason: "HEAD_FIRST".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let original = queue.claim(now).unwrap().unwrap();
    queue.retry(&original, now, "HISTORY_HTTP_STATUS").unwrap();
    let mut due = queue.status().unwrap().jobs[0].due_ms;
    assert_eq!(due, now + 2 * limits.retry_min_ms);
    for _ in 0..10 {
        let claim = queue.claim(due).unwrap().unwrap();
        assert_eq!((claim.from, claim.to), (original.from, original.to));
        queue
            .retry(&claim, due, "HISTORY_HTTP_RETRY_AFTER")
            .unwrap();
        let status = queue.status().unwrap();
        assert_eq!(status.jobs[0].consecutive_failures, 1);
        assert_eq!(status.jobs[0].due_ms, due + limits.retry_min_ms);
        assert!(queue.claim(status.jobs[0].due_ms - 1).unwrap().is_none());
        due = status.jobs[0].due_ms;
    }
    let claim = queue.claim(due).unwrap().unwrap();
    queue.retry(&claim, due, "HISTORY_HTTP_STATUS").unwrap();
    assert_eq!(
        queue.status().unwrap().jobs[0].due_ms,
        due + 4 * limits.retry_min_ms
    );
    drop(queue);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn huge_interval_is_one_durable_job_and_old_scope_claim_is_fenced() {
    let (path, db, q) = fixture(HistoryLimits::default());
    baseline(
        &db,
        1,
        1,
        "scope-a",
        1_000_000_000,
        vec![xone_domain::Gap {
            from: 1,
            to: 999_999_999,
            reason: "HEAD_FIRST".into(),
        }],
    );
    let status = q.status().unwrap();
    assert_eq!(status.jobs.len(), 1);
    assert_eq!(status.jobs[0].next, Some(1));
    let claim = q.claim(1000).unwrap().unwrap();
    baseline(
        &db,
        2,
        1,
        "scope-b",
        1_000_000_001,
        vec![xone_domain::Gap {
            from: 1,
            to: 999_999_999,
            reason: "PARTIAL_SCOPE".into(),
        }],
    );
    assert!(q.retry(&claim, 1001, "late-old-dataset").is_err());
    assert_ne!(q.status().unwrap().epoch, claim.epoch);
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}
#[test]
fn history_count_budget_and_pause_cannot_block_online_or_grant_ready() {
    let limits = HistoryLimits {
        max_jobs: 1,
        ..HistoryLimits::default()
    };
    let (path, db, q) = fixture(limits);
    baseline(
        &db,
        1,
        1,
        "scope",
        100,
        vec![
            xone_domain::Gap {
                from: 1,
                to: 10,
                reason: "first".into(),
            },
            xone_domain::Gap {
                from: 20,
                to: 30,
                reason: "second".into(),
            },
        ],
    );
    assert!(db.lock().unwrap().current().is_some());
    assert_eq!(q.status().unwrap().last_error, "HISTORY_QUEUE_BUDGET");
    q.set_paused(true).unwrap();
    assert!(q.claim(1000).unwrap().is_none());
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

fn empty_page(c: &HistoryClaim) -> HistoryPage {
    use serde_json::json;
    let response =
        |method: &str, params: serde_json::Value, result: serde_json::Value| RpcReceipt {
            method: method.into(),
            params,
            response: serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result})).unwrap(),
        };
    let head = json!({"blockhash":c.head.hash,"previousBlockhash":c.head.parent_hash,"parentSlot":0,"blockTime":1});
    let hp = json!([c.head.slot,{"encoding":"json","transactionDetails":"none","commitment":"finalized"}]);
    HistoryPage {
        dataset: c.dataset.clone(),
        canonical_revision: c.canonical_revision,
        history_epoch: c.epoch.clone(),
        verification: "PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2".into(),
        historical_accounts_complete: false,
        skipped: vec![xone_domain::Gap {
            from: c.from,
            to: c.to,
            reason: "GETBLOCKS_FINALIZED_AT_BOUND_HEAD".into(),
        }],
        genesis_hash: c.dataset.genesis_hash.clone(),
        source_fingerprint: c.dataset.source_fingerprint.clone(),
        rpc_source_fingerprint: None,
        from: c.from,
        to: c.to,
        head: c.head.clone(),
        produced: vec![],
        raw: vec![
            response("getGenesisHash", json!([]), json!(c.dataset.genesis_hash)),
            response(
                "getSlot",
                json!([{"commitment":"finalized"}]),
                json!(c.head.slot),
            ),
            response("getBlock", hp.clone(), head.clone()),
            response(
                "getBlocks",
                json!([c.from,c.to,{"commitment":"finalized"}]),
                json!([]),
            ),
            response("getBlock", hp, head),
            response(
                "getSlot",
                json!([{"commitment":"finalized"}]),
                json!(c.head.slot),
            ),
            response("getGenesisHash", json!([]), json!(c.dataset.genesis_hash)),
        ],
    }
}

fn history_block(slot: u64, id: u8, parent_slot: u64, parent_id: u8) -> HistoryBlock {
    HistoryBlock {
        slot,
        hash: bs58::encode([id; 32]).into_string(),
        parent_slot,
        parent_hash: bs58::encode([parent_id; 32]).into_string(),
        transactions: serde_json::json!([]),
    }
}

fn linked_page(c: &HistoryClaim, block: HistoryBlock, successor: HistoryBlock) -> HistoryPage {
    use serde_json::{json, Value};
    let mut page = empty_page(c);
    page.skipped.clear();
    assert_eq!(c.from, block.slot);
    if c.to > block.slot {
        page.skipped.push(xone_domain::Gap {
            from: block.slot + 1,
            to: c.to,
            reason: "GETBLOCKS_FINALIZED_AT_BOUND_HEAD".into(),
        });
    }
    let successor_is_head = successor.slot == c.head.slot;
    let response = |result: Value| {
        serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result})).unwrap()
    };
    for r in &mut page.raw {
        if r.method == "getBlock" {
            let mut v: Value = serde_json::from_slice(&r.response).unwrap();
            v["result"]["parentSlot"] = if successor_is_head {
                json!(successor.parent_slot)
            } else {
                json!(c.head.slot - 1)
            };
            r.response = serde_json::to_vec(&v).unwrap();
        } else if r.method == "getBlocks" {
            r.response = response(json!([block.slot]));
        }
    }
    if !successor_is_head {
        page.raw.push(RpcReceipt {
            method: "getBlocksWithLimit".into(),
            params: json!([c.to+1,1,{"commitment":"finalized"}]),
            response: response(json!([successor.slot])),
        });
    }
    for (b, details) in [
        (&block, "full"),
        (&block, "signatures"),
        (&successor, "none"),
    ] {
        if details == "none" && successor_is_head {
            continue;
        }
        let mut result = json!({"blockhash":b.hash,"previousBlockhash":b.parent_hash,"parentSlot":b.parent_slot,"blockTime":1});
        match details {
            "full" => result["transactions"] = b.transactions.clone(),
            "signatures" => {
                result["signatures"] = json!(b
                    .transactions
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tx| &tx["transaction"]["signatures"][0])
                    .collect::<Vec<_>>())
            }
            _ => {}
        }
        page.raw.push(RpcReceipt {
            method: "getBlock".into(),
            params: json!([b.slot,{"encoding":"json","transactionDetails":details,"commitment":"finalized","maxSupportedTransactionVersion":1}]),
            response: response(result),
        });
    }
    page.produced = vec![block];
    page
}

#[test]
fn adjacent_pages_compare_both_block_hashes_after_reopen_in_either_order() {
    enum Archive {
        Indexed,
        ReceiptOnly,
        DenseWithoutSuccessor,
    }
    for (first_slot, second_slot, archived_format) in [
        (1, 2, Archive::Indexed),
        (2, 1, Archive::Indexed),
        (1, 2, Archive::ReceiptOnly),
        (2, 1, Archive::ReceiptOnly),
        (1, 2, Archive::DenseWithoutSuccessor),
    ] {
        let limits = HistoryLimits::default();
        let (path, db, q) = fixture(limits.clone());
        let gap = |slot| xone_domain::Gap {
            from: slot,
            to: slot,
            reason: "history evidence".into(),
        };
        // Both pages are valid in isolation, including the conflicting view below.
        let page = |c: &HistoryClaim, first_hash, second_hash| match c.from {
            1 => linked_page(
                c,
                history_block(1, first_hash, 0, 0),
                history_block(2, second_hash, 1, first_hash),
            ),
            2 => linked_page(
                c,
                history_block(2, second_hash, 1, first_hash),
                history_block(3, 3, 2, second_hash),
            ),
            _ => panic!("unexpected claim"),
        };
        baseline(&db, 1, 1, "scope", 10, vec![gap(first_slot)]);
        let now = xone_observability::now_ms();
        let first = q.claim(now).unwrap().unwrap();
        q.complete(&first, page(&first, 1, 2), now).unwrap();
        drop(q);
        drop(db);

        if !matches!(archived_format, Archive::Indexed) {
            let db = rocksdb::DB::open_default(&path).unwrap();
            let namespace = xone_domain::hash(&first.dataset).unwrap();
            for boundary in [first.from, first.to + 1] {
                db.delete(format!(
                    "history_boundary/v1/{namespace}/{:020}/{boundary:020}",
                    first.canonical_revision
                ))
                .unwrap();
            }
            if matches!(archived_format, Archive::DenseWithoutSuccessor) {
                // The oldest dense pages proved the last block, before successor capture.
                let mut archived = page(&first, 1, 2);
                archived.verification = "PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_RAW_V1".into();
                archived.raw.retain(|r| {
                    r.method != "getBlocksWithLimit"
                        && (r.method != "getBlock"
                            || (r.params[0] != second_slot
                                && r.params[1]["transactionDetails"] != "signatures"))
                });
                let key = format!(
                    "history_replay/v1/{namespace}/{:020}/{:020}-{:020}",
                    first.canonical_revision, first.from, first.to
                );
                let mut legacy = serde_json::to_value(&archived).unwrap();
                for (row, receipt) in legacy["raw"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .zip(archived.raw)
                {
                    row["response"] = serde_json::json!(receipt.response);
                }
                db.put(key, serde_json::to_vec(&legacy).unwrap()).unwrap();
            }
        }
        let db = Arc::new(Mutex::new(
            Store::open(&path, "chain-parser-rust", 1).unwrap(),
        ));
        let registration = HistoryRegistration::new(
            "solana:localnet",
            "localnet",
            "http://127.0.0.1:1",
            true,
            limits,
        )
        .unwrap();
        let q = HistoryQueue::open(db.clone(), registration).unwrap();
        assert_eq!(q.pages(1).unwrap()[0].from, first_slot);
        baseline(&db, 2, 1, "scope", 10, vec![gap(second_slot)]);
        let now = xone_observability::now_ms();
        let second = q.claim(now).unwrap().unwrap();
        assert_eq!(second.from, second_slot);
        assert_eq!(first.canonical_revision, second.canonical_revision);
        let hashes = if matches!(archived_format, Archive::DenseWithoutSuccessor) {
            &[(99, 2)][..]
        } else {
            &[(99, 2), (1, 99)][..]
        };
        for &(first_hash, second_hash) in hashes {
            assert_eq!(
                q.complete(&second, page(&second, first_hash, second_hash), now)
                    .unwrap_err()
                    .0,
                "HISTORY_ADJACENT_PAGE_CONFLICT"
            );
        }
        let status = q.status().unwrap();
        assert_eq!(status.records, 1);
        assert_eq!(
            status.covered_ranges,
            vec![xone_domain::Gap {
                reason: "PUBLIC_FINALIZED_TRANSACTIONS_META_RAW_V1".into(),
                ..gap(first_slot)
            }]
        );
        assert!(status.jobs.iter().any(|job| job.next == Some(second_slot)));
        assert!(db.lock().unwrap().current().is_some());
        q.complete(&second, page(&second, 1, 2), now).unwrap();
        let status = q.status().unwrap();
        assert_eq!(status.records, 2);
        assert_eq!(status.covered_ranges.len(), 1);
        assert_eq!(
            (status.covered_ranges[0].from, status.covered_ranges[0].to),
            (1, 2)
        );
        drop(q);
        drop(db);
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[test]
fn history_archives_keep_exact_response_bytes_within_the_page_budget() {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    let limits = HistoryLimits {
        max_response_bytes: 32 << 10,
        max_batch_bytes: 48 << 10,
        ..HistoryLimits::default()
    };
    let (path, db, q) = fixture(limits.clone());
    baseline(
        &db,
        1,
        1,
        "scope",
        2,
        vec![xone_domain::Gap {
            from: 1,
            to: 1,
            reason: "gap".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let claim = q.claim(now).unwrap().unwrap();
    let mut block = history_block(1, 1, 0, 0);
    block.hash = claim.head.parent_hash.clone();
    let payer = Ed25519KeyPair::from_seed_unchecked(&[9; 32]).unwrap();
    let mut message = vec![1, 0, 0, 1]; // One writable signer and one static account.
    message.extend_from_slice(payer.public_key().as_ref());
    message.extend_from_slice(&[2; 32]);
    message.push(0); // No instructions.
    block.transactions = json!([{
        "version":"legacy",
        "meta":{"err":null,"fee":5000,"preBalances":[6000],"postBalances":[1000],
                "logMessages":["S".repeat(24 << 10)]},
        "transaction":{"signatures":[bs58::encode(payer.sign(&message)).into_string()],
                       "message":{"header":{"numRequiredSignatures":1,
                                            "numReadonlySignedAccounts":0,
                                            "numReadonlyUnsignedAccounts":0},
                                  "accountKeys":[bs58::encode(payer.public_key().as_ref()).into_string()],
                                  "instructions":[],
                                  "recentBlockhash":bs58::encode([2u8;32]).into_string()}},
    }]);
    let mut successor = history_block(2, 2, 1, 1);
    successor.hash = claim.head.hash.clone();
    successor.parent_hash = block.hash.clone();
    let page = linked_page(&claim, block, successor);

    let duplicated = serde_json::to_vec(&page).unwrap();
    let mut legacy = serde_json::to_value(&page).unwrap();
    for (row, receipt) in legacy["raw"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(&page.raw)
    {
        assert!(row["response"].is_string());
        row["response"] = json!(receipt.response);
    }
    let legacy = serde_json::to_vec(&legacy).unwrap();
    assert!(legacy.len() > limits.max_batch_bytes);
    assert!(duplicated.len() > limits.max_batch_bytes);
    let legacy = HistoryPage::decode(&legacy).unwrap();
    let mut invalid = page.clone();
    invalid.produced[0].transactions = serde_json::Value::Null;
    let mut missing_witness = invalid.clone();
    missing_witness
        .raw
        .retain(|receipt| receipt.params[1]["transactionDetails"] != "signatures");
    assert_eq!(
        HistoryPage::decode(&serde_json::to_vec(&missing_witness).unwrap())
            .unwrap_err()
            .0,
        "HISTORY_TRANSACTION_SIGNATURE_EVIDENCE_MISSING"
    );
    let mut mismatched_time = invalid.clone();
    let witness = mismatched_time
        .raw
        .iter_mut()
        .find(|receipt| receipt.params[1]["transactionDetails"] == "signatures")
        .unwrap();
    let mut body: serde_json::Value = serde_json::from_slice(&witness.response).unwrap();
    body["result"]["blockTime"] = json!(body["result"]["blockTime"].as_u64().unwrap_or(0) + 1);
    witness.response = serde_json::to_vec(&body).unwrap();
    assert_eq!(
        HistoryPage::decode(&serde_json::to_vec(&mismatched_time).unwrap())
            .unwrap_err()
            .0,
        "HISTORY_TRANSACTION_SIGNATURE_MISMATCH"
    );
    let mut changed_message = invalid.clone();
    let full = changed_message
        .raw
        .iter_mut()
        .find(|receipt| receipt.params[1]["transactionDetails"] == "full")
        .unwrap();
    let mut body: serde_json::Value = serde_json::from_slice(&full.response).unwrap();
    body["result"]["transactions"][0]["transaction"]["message"]["recentBlockhash"] =
        json!(bs58::encode([3u8; 32]).into_string());
    full.response = serde_json::to_vec(&body).unwrap();
    assert_eq!(
        HistoryPage::decode(&serde_json::to_vec(&changed_message).unwrap())
            .unwrap_err()
            .0,
        "HISTORY_TRANSACTION_SIGNATURE_INVALID"
    );
    assert_eq!(
        q.complete(&claim, invalid, now).unwrap_err().0,
        "HISTORY_FACT_MISMATCH"
    );
    let mut invalid = page.clone();
    invalid.produced[0].transactions[0]["meta"]["fee"] = json!(1);
    assert_eq!(
        q.complete(&claim, invalid, now).unwrap_err().0,
        "HISTORY_FACT_MISMATCH"
    );
    assert_eq!(q.status().unwrap().records, 0);
    q.complete(&claim, page, now).unwrap();
    let stored = q.pages(1).unwrap().pop().unwrap();
    assert!(stored
        .raw
        .iter()
        .map(|r| &r.response)
        .eq(legacy.raw.iter().map(|r| &r.response)));
    assert_eq!(
        stored.produced[0].transactions,
        legacy.produced[0].transactions
    );
    let status = q.status().unwrap();
    assert_eq!(status.records, 1);
    assert!(status.bytes < limits.max_batch_bytes as u64);

    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn history_budget_retries_narrow_only_the_claim_and_restore_after_reopen() {
    let limits = HistoryLimits {
        page_slots: 16,
        ..HistoryLimits::default()
    };
    let (path, db, q) = fixture(limits.clone());
    baseline(
        &db,
        1,
        1,
        "scope",
        32,
        vec![xone_domain::Gap {
            from: 1,
            to: 25,
            reason: "gap".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let full = q.claim(now).unwrap().unwrap();
    assert_eq!((full.from, full.to), (1, 16));
    q.retry(&full, now, "HISTORY_GENESIS_MISMATCH").unwrap();
    let due = q.status().unwrap().jobs[0].due_ms;
    let full = q.claim(due).unwrap().unwrap();
    assert_eq!((full.from, full.to), (1, 16));
    q.retry(&full, due, "HISTORY_HTTP_RATE_LIMIT").unwrap();
    let due = q.status().unwrap().jobs[0].due_ms;
    assert!(q.renew(&full, due).is_err());
    drop(q);
    drop(db);

    let db = Arc::new(Mutex::new(
        Store::open(&path, "chain-parser-rust", 1).unwrap(),
    ));
    let q = HistoryQueue::open(
        db.clone(),
        HistoryRegistration::new(
            "solana:localnet",
            "localnet",
            "http://127.0.0.1:1",
            true,
            limits,
        )
        .unwrap(),
    )
    .unwrap();
    let mut now = due;
    for (expected_to, reason) in [
        (8, "HISTORY_RESPONSE_BUDGET"),
        (4, "HISTORY_PAGE_BUDGET"),
        (2, "HISTORY_SOURCE_DEADLINE"),
    ] {
        let claim = q.claim(now).unwrap().unwrap();
        assert_eq!(
            (claim.from, claim.to, claim.head.slot),
            (1, expected_to, 32)
        );
        q.retry(&claim, now, reason).unwrap();
        now = q.status().unwrap().jobs[0].due_ms;
    }
    let claim = q.claim(now).unwrap().unwrap();
    assert_eq!((claim.from, claim.to), (1, 1));
    q.retry(&claim, now, "HISTORY_RESPONSE_BUDGET").unwrap();
    let status = q.status().unwrap();
    assert_eq!(status.records, 0);
    assert_eq!(status.jobs[0].next, Some(1));
    let claim = q.claim(status.jobs[0].due_ms).unwrap().unwrap();
    assert_eq!((claim.from, claim.to), (1, 1));
    q.complete(&claim, empty_page(&claim), status.jobs[0].due_ms)
        .unwrap();
    let next = q.claim(status.jobs[0].due_ms).unwrap().unwrap();
    assert_eq!((next.from, next.to), (2, 2));
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn learned_width_and_consecutive_backoff_survive_restart_without_changing_old_leases() {
    let limits = HistoryLimits {
        page_slots: 8,
        ..HistoryLimits::default()
    };
    let (path, db, q) = fixture(limits.clone());
    baseline(
        &db,
        1,
        1,
        "scope",
        40,
        vec![
            xone_domain::Gap {
                from: 1,
                to: 12,
                reason: "first".into(),
            },
            xone_domain::Gap {
                from: 20,
                to: 31,
                reason: "second".into(),
            },
        ],
    );
    let now = xone_observability::now_ms();
    let first = q.claim(now).unwrap().unwrap();
    let independent = q.claim(now).unwrap().unwrap();
    assert_eq!((independent.from, independent.to), (20, 27));
    q.retry(&first, now, "HISTORY_RESPONSE_BUDGET").unwrap();
    assert_eq!(q.status().unwrap().page_slots_hint, Some(4));
    q.cancel(&independent, now).unwrap();
    drop(q);
    drop(db);

    let db = Arc::new(Mutex::new(
        Store::open(&path, "chain-parser-rust", 1).unwrap(),
    ));
    let q = HistoryQueue::open(
        db.clone(),
        HistoryRegistration::new(
            "solana:localnet",
            "localnet",
            "http://127.0.0.1:1",
            true,
            limits.clone(),
        )
        .unwrap(),
    )
    .unwrap();
    let job = |from| {
        q.status()
            .unwrap()
            .jobs
            .into_iter()
            .find(|job| job.from == from)
            .unwrap()
    };
    assert_eq!(job(1).consecutive_failures, 1);
    let inherited = q.claim(now).unwrap().unwrap();
    assert_eq!(
        (inherited.from, inherited.to, inherited.head.slot),
        (20, 23, 40)
    );
    q.cancel(&inherited, now).unwrap();
    let due = job(1).due_ms;
    let narrowed = q.claim(due).unwrap().unwrap();
    assert_eq!((narrowed.from, narrowed.to), (1, 4));
    q.complete(&narrowed, empty_page(&narrowed), due).unwrap();
    assert_eq!(job(1).consecutive_failures, 0);
    let next = q.claim(due).unwrap().unwrap();
    assert_eq!((next.from, next.to), (5, 8));
    assert!(next.attempt > first.attempt + 1);
    q.retry(&next, due, "HISTORY_GENESIS_MISMATCH").unwrap();
    let pending = job(1);
    assert_eq!(pending.consecutive_failures, 1);
    assert_eq!(pending.due_ms, due + limits.retry_min_ms * 2);

    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn restart_cursor_lease_cancel_and_renew_are_persistent_and_fenced() {
    let (path, db, q) = fixture(HistoryLimits {
        page_slots: 2,
        ..HistoryLimits::default()
    });
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 6,
            reason: "restart".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let first = q.claim(now).unwrap().unwrap();
    let renewed = q.renew(&first, now + 1).unwrap();
    assert!(q.cancel(&first, now + 1).is_err());
    q.complete(&renewed, empty_page(&renewed), now + 2).unwrap();
    assert_eq!(q.status().unwrap().jobs[0].next, Some(3));
    let in_flight = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    let registration = HistoryRegistration::new(
        "solana:localnet",
        "localnet",
        "http://127.0.0.1:1",
        true,
        HistoryLimits {
            page_slots: 2,
            ..HistoryLimits::default()
        },
    )
    .unwrap();
    drop(q);
    drop(db);
    let db = Arc::new(Mutex::new(
        Store::open(&path, "chain-parser-rust", 1).unwrap(),
    ));
    let q = HistoryQueue::open(db.clone(), registration).unwrap();
    assert!(q
        .complete(
            &in_flight,
            empty_page(&in_flight),
            xone_observability::now_ms()
        )
        .is_err());
    let next = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    assert_eq!(next.from, 3);
    assert_ne!(next.epoch, in_flight.epoch);
    q.cancel(&next, xone_observability::now_ms()).unwrap();
    assert!(q
        .complete(&next, empty_page(&next), xone_observability::now_ms())
        .is_err());
    let next = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    assert!(next.attempt > in_flight.attempt);
    let live = db.lock().unwrap().persisted_snapshot().unwrap().unwrap();
    q.complete(&next, empty_page(&next), xone_observability::now_ms())
        .unwrap();
    assert_eq!(
        db.lock().unwrap().persisted_snapshot().unwrap().unwrap(),
        live
    );
    assert_eq!(q.pages(2).unwrap().len(), 2);
    assert!(
        db.lock().unwrap().current().is_none(),
        "history replay cannot grant online readiness after reopen"
    );
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}
#[test]
fn byte_quota_future_raw_identity_and_canonical_revision_reject_results() {
    let (path, db, q) = fixture(HistoryLimits {
        max_history_bytes: 1,
        page_slots: 1,
        ..HistoryLimits::default()
    });
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 9,
            reason: "gap".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let claim = q.claim(now).unwrap().unwrap();
    let mut wrong = empty_page(&claim);
    wrong.genesis_hash = "different".into();
    assert!(q.complete(&claim, wrong, now).is_err());
    let mut future = empty_page(&claim);
    future.to = 11;
    assert!(q.complete(&claim, future, now).is_err());
    let mut missing = empty_page(&claim);
    missing.raw.retain(|r| r.method != "getBlocks");
    assert!(q.complete(&claim, missing, now).is_err());
    assert_eq!(
        q.complete(&claim, empty_page(&claim), now).unwrap_err().0,
        "HISTORY_FACT_BUDGET"
    );
    assert_eq!(q.status().unwrap().records, 0);
    baseline(
        &db,
        2,
        2,
        "scope",
        11,
        vec![xone_domain::Gap {
            from: 1,
            to: 10,
            reason: "canonical-reorg".into(),
        }],
    );
    assert!(q
        .retry(&claim, xone_observability::now_ms(), "old epoch")
        .is_err());
    assert!(q.status().unwrap().canonical_revision > claim.canonical_revision);
    assert!(db.lock().unwrap().current().is_some());
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn archive_quota_retries_wide_pages_and_resumes_after_a_larger_budget() {
    let limits = HistoryLimits {
        max_history_bytes: 8192,
        page_slots: 2,
        ..HistoryLimits::default()
    };
    let (path, db, q) = fixture(limits.clone());
    let registration = |limits| {
        HistoryRegistration::new(
            "solana:localnet",
            "localnet",
            "http://127.0.0.1:1",
            true,
            limits,
        )
        .unwrap()
    };
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 7,
            reason: "gap".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let first = q.claim(now).unwrap().unwrap();
    q.complete(&first, empty_page(&first), now).unwrap();
    let large_page = |claim| {
        let mut page = empty_page(claim);
        let raw = &mut page.raw[0].response;
        raw.resize(raw.len() + 8192, b' ');
        page
    };
    let wide = q.claim(now).unwrap().unwrap();
    assert_eq!((wide.from, wide.to), (3, 4));
    let reason = q.complete(&wide, large_page(&wide), now).unwrap_err().0;
    assert_eq!(reason, "HISTORY_REMAINING_BYTES");
    q.retry(&wide, now, &reason).unwrap();
    let waiting = q.status().unwrap();
    assert_eq!(waiting.records, 1);
    assert_eq!(waiting.page_slots_hint, None);
    let due = waiting.jobs[0].due_ms;
    let narrower = q.claim(due).unwrap().unwrap();
    assert_eq!((narrower.from, narrower.to), (3, 3));
    q.complete(&narrower, empty_page(&narrower), due).unwrap();
    let unfinished = q.claim(due).unwrap().unwrap();
    assert_eq!((unfinished.from, unfinished.to), (4, 4));
    let reason = q
        .complete(&unfinished, large_page(&unfinished), due)
        .unwrap_err()
        .0;
    assert_eq!(reason, "HISTORY_FACT_BUDGET");
    q.retry(&unfinished, due, &reason).unwrap();
    let paused = q.status().unwrap();
    assert_eq!(paused.source_status, "QUOTA_PAUSED");
    assert_eq!(paused.records, 2);
    assert_eq!(paused.covered_ranges[0].to, 3);
    assert!(paused.bytes < limits.max_history_bytes);
    let old = q.pages(2).unwrap();
    drop(q);
    drop(db);

    let db = Arc::new(Mutex::new(
        Store::open(&path, "chain-parser-rust", 1).unwrap(),
    ));
    let unchanged = HistoryQueue::open(db.clone(), registration(limits.clone())).unwrap();
    assert!(unchanged
        .claim(due + limits.retry_max_ms)
        .unwrap()
        .is_none());
    let enlarged = HistoryQueue::open(
        db.clone(),
        registration(HistoryLimits {
            max_history_bytes: 64 << 10,
            ..limits
        }),
    )
    .unwrap();
    let resumed = enlarged.claim(due).unwrap().unwrap();
    assert_eq!((resumed.from, resumed.to), (4, 4));
    assert_ne!(resumed.epoch, unfinished.epoch);
    assert!(enlarged
        .complete(&unfinished, large_page(&unfinished), due)
        .is_err());
    enlarged
        .complete(&resumed, large_page(&resumed), due)
        .unwrap();
    let restored = enlarged.status().unwrap();
    assert_eq!(restored.records, 3);
    assert_eq!(restored.covered_ranges[0].to, 4);
    assert_eq!(restored.source_status, "PUBLIC_FINALIZED_TRANSACTIONS_ONLY");
    assert!(
        serde_json::to_vec(&old).unwrap()
            == serde_json::to_vec(&enlarged.pages(2).unwrap()).unwrap()
    );

    drop(enlarged);
    drop(unchanged);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}
#[test]
fn expired_attempt_and_invalid_limits_never_authorize_results() {
    let (path, db, q) = fixture(HistoryLimits::default());
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 9,
            reason: "gap".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let c = q.claim(now).unwrap().unwrap();
    assert!(q.complete(&c, empty_page(&c), c.lease_until_ms).is_err());
    let reclaimed = q.claim(c.lease_until_ms).unwrap().unwrap();
    assert!(reclaimed.attempt > c.attempt);
    assert!(q.retry(&c, now, "old attempt").is_err());
    assert!(HistoryLimits {
        page_slots: 129,
        ..HistoryLimits::default()
    }
    .validate()
    .is_err());
    assert!(HistoryLimits {
        max_response_bytes: 0,
        ..HistoryLimits::default()
    }
    .validate()
    .is_err());
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn superseded_source_capability_and_false_account_completeness_are_rejected() {
    let (path, db, q) = fixture(HistoryLimits::default());
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 9,
            reason: "gap".into(),
        }],
    );
    let claim = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    let mut page = empty_page(&claim);
    page.historical_accounts_complete = true;
    assert!(q
        .complete(&claim, page, xone_observability::now_ms())
        .is_err());
    let replacement = HistoryQueue::open(
        db.clone(),
        HistoryRegistration::new(
            "solana:localnet",
            "localnet",
            "http://127.0.0.1:2",
            true,
            HistoryLimits::default(),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(q
        .complete(&claim, empty_page(&claim), xone_observability::now_ms())
        .is_err());
    assert!(replacement.claim(xone_observability::now_ms()).is_err());
    baseline(
        &db,
        2,
        1,
        "scope",
        11,
        vec![xone_domain::Gap {
            from: 1,
            to: 10,
            reason: "new-public-source".into(),
        }],
    );
    let next = replacement
        .claim(xone_observability::now_ms())
        .unwrap()
        .unwrap();
    assert_ne!(
        next.dataset.source_fingerprint,
        claim.dataset.source_fingerprint
    );
    assert_ne!(next.epoch, claim.epoch);
    assert_eq!(replacement.status().unwrap().records, 0);
    drop(q);
    drop(replacement);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn full_count_queue_defers_tail_then_retires_terminal_jobs_without_losing_watermarks() {
    let (path, db, q) = fixture(HistoryLimits {
        max_jobs: 1,
        ..HistoryLimits::default()
    });
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 9,
            reason: "old".into(),
        }],
    );
    let first = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    let mut advanced = db.lock().unwrap().persisted_snapshot().unwrap().unwrap();
    let successor = history_block(20, 20, 10, 100);
    advanced.reference.online_generation = 2;
    advanced.reference.journal_seq = 2;
    advanced.reference.block.number_or_slot = successor.slot;
    advanced.reference.block.hash = successor.hash.clone();
    advanced.reference.block.parent_hash = successor.parent_hash.clone();
    db.lock().unwrap().publish_baseline(advanced).unwrap();
    assert!(q.status().unwrap().gap_sync_pending);
    assert_eq!(q.status().unwrap().jobs.len(), 1);
    q.complete(&first, empty_page(&first), xone_observability::now_ms())
        .unwrap();
    let next = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    assert_eq!(next.from, 10);
    assert_eq!(next.to, 19);
    assert_eq!(q.status().unwrap().jobs.len(), 1);
    q.complete(
        &next,
        linked_page(&next, history_block(10, 100, 0, 99), successor),
        xone_observability::now_ms(),
    )
    .unwrap();
    assert_eq!(q.status().unwrap().covered_ranges[0].from, 1);
    assert_eq!(q.status().unwrap().covered_ranges[0].to, 19);
    assert_eq!(q.status().unwrap().records, 2);
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn a_declared_gap_can_join_two_unclaimed_ranges_at_capacity() {
    let (path, db, q) = fixture(HistoryLimits {
        max_jobs: 2,
        ..HistoryLimits::default()
    });
    let gap = |from, to| xone_domain::Gap {
        from,
        to,
        reason: "declared".into(),
    };
    baseline(&db, 1, 1, "scope", 40, vec![gap(1, 9), gap(20, 29)]);
    assert_eq!(q.status().unwrap().jobs.len(), 2);
    baseline(&db, 2, 1, "scope", 40, vec![gap(10, 19)]);
    let status = q.status().unwrap();
    assert!(!status.gap_sync_pending);
    assert_eq!(status.jobs.len(), 1);
    assert_eq!((status.jobs[0].from, status.jobs[0].to), (1, 29));
    assert_eq!(status.jobs[0].attempt, 0);
    assert!(status.covered_ranges.is_empty());
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn contiguous_tail_stays_bounded_without_rebinding_a_leased_history_page() {
    let limits = HistoryLimits {
        max_jobs: 2,
        page_slots: 4,
        ..HistoryLimits::default()
    };
    let (path, db, q) = fixture(limits.clone());
    let recovery_head = 6_480_100;
    baseline(
        &db,
        1,
        1,
        "scope",
        recovery_head,
        vec![xone_domain::Gap {
            from: 100,
            to: recovery_head - 1,
            reason: "HEAD_FIRST".into(),
        }],
    );
    let now = xone_observability::now_ms();
    let inflight = q.claim(now).unwrap().unwrap();
    for generation in 2..=161 {
        baseline(
            &db,
            generation,
            1,
            "scope",
            recovery_head + generation - 1,
            vec![],
        );
    }
    let status = q.status().unwrap();
    let current_head = recovery_head + 160;
    assert_eq!(status.head.unwrap().slot, current_head);
    assert_eq!(status.next_tail_to_enqueue, current_head);
    assert!(!status.gap_sync_pending);
    assert_eq!(status.jobs.len(), 2);
    let held = status.jobs.iter().find(|j| j.id == inflight.id).unwrap();
    assert_eq!(held.attempt, inflight.attempt);
    assert_eq!(held.lease_until_ms, inflight.lease_until_ms);
    assert_eq!(held.claim_head.as_ref(), Some(&inflight.head));
    assert_eq!(held.to, recovery_head - 1);
    let tail = status.jobs.iter().find(|j| j.attempt == 0).unwrap();
    assert_eq!(
        (tail.from, tail.next, tail.to),
        (recovery_head, Some(recovery_head), current_head - 1)
    );
    assert_eq!(tail.bound_head.slot, current_head);
    q.complete(
        &inflight,
        empty_page(&inflight),
        xone_observability::now_ms(),
    )
    .unwrap();
    let live = db.lock().unwrap().persisted_snapshot().unwrap().unwrap();
    drop(q);
    drop(db);

    let db = Arc::new(Mutex::new(
        Store::open(&path, "chain-parser-rust", 1).unwrap(),
    ));
    let reg = HistoryRegistration::new(
        "solana:localnet",
        "localnet",
        "http://127.0.0.1:1",
        true,
        limits,
    )
    .unwrap();
    let q = HistoryQueue::open(db.clone(), reg).unwrap();
    let next = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    assert_eq!((next.from, next.to), (104, 107));
    assert_eq!(next.head.slot, recovery_head);
    assert_eq!(q.status().unwrap().next_tail_to_enqueue, current_head);
    assert_eq!(
        db.lock().unwrap().persisted_snapshot().unwrap().unwrap(),
        live
    );
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn head_first_baseline_fences_old_attempt_but_keeps_canonical_history_revision() {
    let (path, db, q) = fixture(HistoryLimits::default());
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 9,
            reason: "HEAD_FIRST_INITIAL".into(),
        }],
    );
    let old = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    baseline(
        &db,
        2,
        1,
        "scope",
        20,
        vec![xone_domain::Gap {
            from: 1,
            to: 19,
            reason: "HEAD_FIRST_NEW_BASELINE".into(),
        }],
    );
    assert_ne!(q.status().unwrap().epoch, old.epoch);
    assert_eq!(
        q.status().unwrap().canonical_revision,
        old.canonical_revision
    );
    assert!(q
        .complete(&old, empty_page(&old), xone_observability::now_ms())
        .is_err());
    let current = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    assert!(current.attempt > old.attempt);
    assert_eq!(current.head, old.head);
    q.complete(&current, empty_page(&current), xone_observability::now_ms())
        .unwrap();
    assert!(db.lock().unwrap().current().is_some());
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn trailing_absence_without_a_successor_header_is_unknown_not_skipped() {
    let (path, db, q) = fixture(HistoryLimits {
        page_slots: 2,
        ..HistoryLimits::default()
    });
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 9,
            reason: "gap".into(),
        }],
    );
    let c = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    let mut page = empty_page(&c);
    for receipt in &mut page.raw {
        if receipt.method == "getBlock" {
            let mut v: serde_json::Value = serde_json::from_slice(&receipt.response).unwrap();
            v["result"]["parentSlot"] = serde_json::json!(9);
            receipt.response = serde_json::to_vec(&v).unwrap();
        }
    }
    assert!(
        q.complete(&c, page, xone_observability::now_ms()).is_err(),
        "a pruned/unknown old window cannot become skipped merely because getBlocks returned empty"
    );
    assert_eq!(q.status().unwrap().records, 0);
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn successor_header_can_certify_a_real_empty_finalized_window() {
    use serde_json::json;
    let (path, db, q) = fixture(HistoryLimits {
        page_slots: 2,
        ..HistoryLimits::default()
    });
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 9,
            reason: "gap".into(),
        }],
    );
    let c = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    let mut page = empty_page(&c);
    for r in &mut page.raw {
        if r.method == "getBlock" {
            let mut v: serde_json::Value = serde_json::from_slice(&r.response).unwrap();
            v["result"]["parentSlot"] = json!(9);
            r.response = serde_json::to_vec(&v).unwrap();
        }
    }
    page.raw.push(RpcReceipt {
        method: "getBlocksWithLimit".into(),
        params: json!([3,1,{"commitment":"finalized"}]),
        response: serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":[3]})).unwrap(),
    });
    page.raw.push(RpcReceipt{method:"getBlock".into(),params:json!([3,{"encoding":"json","transactionDetails":"none","commitment":"finalized"}]),response:serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":{"blockhash":bs58::encode([3u8;32]).into_string(),"previousBlockhash":c.head.parent_hash,"parentSlot":0,"blockTime":1}})).unwrap()});
    q.complete(&c, page, xone_observability::now_ms()).unwrap();
    assert_eq!(q.status().unwrap().jobs[0].next, Some(3));
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn a_claim_cannot_expand_its_admitted_interval_within_the_same_head() {
    let (path, db, q) = fixture(HistoryLimits::default());
    baseline(
        &db,
        1,
        1,
        "scope",
        10,
        vec![xone_domain::Gap {
            from: 1,
            to: 2,
            reason: "bounded-request".into(),
        }],
    );
    let mut forged = q.claim(xone_observability::now_ms()).unwrap().unwrap();
    forged.to = 5;
    assert!(
        q.complete(&forged, empty_page(&forged), xone_observability::now_ms())
            .is_err(),
        "same-head facts outside the leased interval cannot advance its cursor"
    );
    assert_eq!(q.status().unwrap().records, 0);
    drop(q);
    drop(db);
    std::fs::remove_dir_all(path).unwrap();
}
