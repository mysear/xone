//! The online head stays fixed so the only expected slots are the union
//! of declarations, independent of the production interval/tail algorithm.
use super::*;
use serde_json::{json, Value};
use xone_kafka_transport::{Cursor, Unit};

fn gap(from: u64, to: u64) -> Gap {
    Gap {
        from,
        to,
        reason: "HEAD_FIRST".into(),
    }
}

// A finalized head whose parent is slot zero witnesses every skipped slot.
// Use the public completion path, including receipt and boundary validation.
pub(super) fn skipped_page(c: &HistoryClaim) -> HistoryPage {
    let receipt = |method: &str, params: Value, result: Value| RpcReceipt {
        method: method.into(),
        params,
        response: serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"result":result})).unwrap(),
    };
    let mut raw = vec![
        receipt("getGenesisHash", json!([]), json!(c.dataset.genesis_hash)),
        receipt(
            "getSlot",
            json!([{"commitment":"finalized"}]),
            json!(c.head.slot),
        ),
        receipt(
            "getBlock",
            json!([c.head.slot,{"commitment":"finalized","encoding":"json","transactionDetails":"none"}]),
            json!({"blockhash":c.head.hash,"previousBlockhash":c.head.parent_hash,"parentSlot":0}),
        ),
        receipt(
            "getBlocks",
            json!([c.from,c.to,{"commitment":"finalized"}]),
            json!([]),
        ),
    ];
    raw.extend_from_within(..3);
    HistoryPage {
        dataset: c.dataset.clone(),
        canonical_revision: c.canonical_revision,
        history_epoch: c.epoch.clone(),
        verification: "PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2".into(),
        historical_accounts_complete: false,
        skipped: history_runtime::skipped_ranges(c.from, c.to, &[]),
        genesis_hash: c.dataset.genesis_hash.clone(),
        source_fingerprint: c.dataset.source_fingerprint.clone(),
        rpc_source_fingerprint: None,
        from: c.from,
        to: c.to,
        head: c.head.clone(),
        produced: vec![],
        raw,
    }
}

#[derive(Default)]
struct Model {
    declared: BTreeSet<u64>,
    completed: BTreeSet<(u64, u64)>, // revision and slot, including applied unknown writes
    last_head: Option<u64>,
}

impl Model {
    fn publish(&mut self, queue: &HistoryQueue, snapshot: &mut Snapshot) {
        if let Some(previous) = self.last_head {
            if snapshot.reference.block.number_or_slot > previous {
                self.declared
                    .extend(previous..snapshot.reference.block.number_or_slot);
            }
        }
        self.last_head = Some(snapshot.reference.block.number_or_slot);
        snapshot.reference.journal_seq += 1;
        snapshot.reference.online_generation += 1;
        let mut db = queue.db.lock().unwrap();
        db.prepare(&Unit {
            kind: "ONLINE_BASELINE_COMMIT".into(),
            snapshot: snapshot.clone(),
            normalized_facts: None,
        })
        .unwrap();
        db.apply_prepared(Cursor {
            topic: "test.recovery-model".into(),
            partition: 0,
            offset: snapshot.reference.journal_seq.try_into().unwrap(),
        })
        .unwrap();
        assert_eq!(db.current().as_ref(), Some(&*snapshot));
        for range in &snapshot.history_gaps {
            self.declared.extend(range.from..=range.to);
        }
    }

    fn complete(&mut self, queue: &HistoryQueue, c: &HistoryClaim, now: u64, fault: Option<bool>) {
        if let Some(applied) = fault {
            queue.db.lock().unwrap().history_fail_write = Some(applied);
        }
        let result = queue.complete(c, skipped_page(c), now);
        if fault.is_some() {
            assert_eq!(result.unwrap_err().0, "HISTORY_IO_OUTCOME_UNKNOWN");
            assert!(queue.db.lock().unwrap().history_uncertain);
        } else {
            result.unwrap();
            assert_eq!(
                queue.complete(c, skipped_page(c), now).unwrap_err().0,
                "HISTORY_STALE_CLAIM"
            );
        }
        if fault != Some(false) {
            for slot in c.from..=c.to {
                assert!(self.declared.contains(&slot), "unexpected slot {slot}");
                assert!(
                    self.completed.insert((c.canonical_revision, slot)),
                    "duplicate slot {slot}"
                );
            }
        }
    }

    fn check(&self, queue: &HistoryQueue, seed: u64, drained: bool) {
        let status = queue.status().unwrap();
        let rev = status.canonical_revision;
        let done: BTreeSet<_> = self
            .completed
            .iter()
            .filter_map(|&(r, slot)| (r == rev).then_some(slot))
            .collect();
        let mut slots = BTreeSet::new();
        for page in queue.pages(16).unwrap() {
            for slot in page.from..=page.to {
                assert!(
                    slots.insert(slot),
                    "seed {seed} duplicate physical slot {slot}"
                );
            }
        }
        assert_eq!(slots, done, "seed {seed} durable completions");
        let covered: Vec<_> = status
            .covered_ranges
            .iter()
            .flat_map(|r| r.from..=r.to)
            .collect();
        assert_eq!(
            covered,
            done.iter().copied().collect::<Vec<_>>(),
            "seed {seed} coverage"
        );
        for range in &status.missing_ranges {
            for slot in range.from..=range.to {
                assert!(
                    slots.insert(slot),
                    "seed {seed} redundant pending slot {slot}"
                );
            }
        }
        if !status.gap_sync_pending {
            assert_eq!(slots, self.declared, "seed {seed} queued and covered");
        }
        if drained {
            assert!(
                !status.gap_sync_pending && status.missing_ranges.is_empty(),
                "seed {seed}"
            );
            assert_eq!(done, self.declared, "seed {seed} final coverage");
            let db = queue.db.lock().unwrap();
            let ledger =
                crate::store::read_page(&db, &queue.registration.chain_key, 128, 0, None).unwrap();
            assert!(!ledger.pending && ledger.next_after.is_none());
            let recorded: BTreeSet<_> = ledger
                .records
                .iter()
                .flat_map(|r| r.gap.from..=r.gap.to)
                .collect();
            assert!(
                recorded.is_subset(&self.declared),
                "seed {seed} persisted ledger declarations"
            );
        }
    }
}

fn poll(queue: &HistoryQueue, now: u64) -> Option<HistoryClaim> {
    {
        let mut db = queue.db.lock().unwrap();
        while crate::store::index_pending(&mut db, &queue.registration.chain_key).unwrap() {}
    }
    for _ in 0..32 {
        let claim = queue.claim(now).unwrap();
        if claim.is_some() || !queue.status().unwrap().gap_sync_pending {
            return claim;
        }
    }
    panic!("ledger resync did not converge");
}

#[derive(Clone, Copy, Debug)]
enum Action {
    Add,
    Remove,
    Tail,
    Complete,
    Corrupt,
    Reopen,
    Revoke,
    Unknown(bool),
}

fn open_queue(base: &Snapshot, label: &str) -> (std::path::PathBuf, HistoryQueue) {
    let path =
        std::env::temp_dir().join(format!("xone-history-model-{}-{label}", std::process::id()));
    let store = Store::open(
        &path,
        &base.reference.owner_service,
        base.reference.owner_assignment_version,
    )
    .unwrap();
    let registration = HistoryRegistration::new(
        &base.reference.block.chain_key,
        "genesis",
        "rpc",
        true,
        HistoryLimits {
            page_slots: 1,
            ..HistoryLimits::default()
        },
    )
    .unwrap();
    let queue = HistoryQueue::open(Arc::new(Mutex::new(store)), registration).unwrap();
    (path, queue)
}

#[test]
fn history_recovery_replayed_catalog_event_keeps_one_durable_request() {
    let mut snapshot = crate::owner_baseline::snapshot(1_000_000);
    snapshot.history_gaps.push(gap(1, 2));
    let (path, mut queue) = open_queue(&snapshot, "catalog");
    let program = crate::rpc::CPMM_PROGRAM;
    queue.catalog_targets = Arc::new(BTreeMap::from([
        ("pool-a".into(), (0, program)),
        ("pool-b".into(), (1, program)),
    ]));
    Model::default().publish(&queue, &mut snapshot);
    let data = bs58::encode(&Sha256::digest(b"global:initialize")[..8]).into_string();
    let stage = |pool: &str| {
        let event = json!({
            "transaction":{"message":{"accountKeys":[program,pool],
                "instructions":[{"programIdIndex":0,"accounts":[1],"data":data}]}},
            "meta":{"err":null}
        });
        let mut requests = BTreeSet::new();
        history_catalog::observe(&queue.catalog_targets, &event, &mut requests);
        assert_eq!(requests, BTreeSet::from([pool.to_owned()]));
        let mut db = queue.db.lock().unwrap();
        let mut batch = WriteBatch::default();
        queue
            .stage_catalog_requests(&db, &mut batch, requests)
            .unwrap();
        write(&mut db, batch).unwrap();
    };
    stage("pool-a");
    stage("pool-b");
    {
        let mut db = queue.db.lock().unwrap();
        db.db.put(KEY, b"null").unwrap();
        db.reopen().unwrap();
    }
    assert!(poll(&queue, xone_observability::now_ms()).is_some());
    stage("pool-a");
    // Check persisted multiplicity before a reader can coalesce duplicates.
    let encoded = queue
        .db
        .lock()
        .unwrap()
        .db
        .get(b"history/catalog-requests-v1")
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&encoded).unwrap(),
        json!(["pool-a", "pool-b"])
    );
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn history_recovery_matches_slot_model_across_100_sequences() {
    use Action::*;
    let base = crate::owner_baseline::snapshot(1_000_000);
    for seed in 1..=100u64 {
        let mut rng = seed;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut actions = [
            Add,
            Add,
            Remove,
            Remove,
            Tail,
            Complete,
            Complete,
            Corrupt,
            Corrupt,
            Reopen,
            Revoke,
            Unknown(false),
            Unknown(true),
        ];
        for i in (1..actions.len()).rev() {
            actions.swap(i, next() as usize % (i + 1));
        }
        let mut snapshot = base.clone();
        snapshot.history_gaps = vec![gap(1, 6), gap(5, 8), gap(12, 12)];
        let (path, queue) = open_queue(&base, &seed.to_string());
        let mut model = Model::default();
        model.publish(&queue, &mut snapshot);
        let mut now = xone_observability::now_ms();
        for action in actions {
            match action {
                Add | Remove => {
                    let gaps = &mut snapshot.history_gaps;
                    if matches!(action, Add) {
                        let from = 1 + next() % 14;
                        gaps.push(gap(from, from + next() % 3));
                    } else if !gaps.is_empty() {
                        gaps.remove(next() as usize % gaps.len());
                    }
                    model.publish(&queue, &mut snapshot);
                }
                Tail => {
                    // Advancing a head while an older claim is admitted can
                    // invalidate its adjacent boundary witness. Keep this
                    // randomized action a pure local-tail case.
                    if queue.status().is_ok_and(|status| status.jobs.is_empty()) {
                        let old_head = snapshot.reference.block.number_or_slot;
                        let new_head = old_head + 1 + next() % 3;
                        snapshot.reference.block.parent_hash =
                            snapshot.reference.block.hash.clone();
                        snapshot.reference.block.hash =
                            bs58::encode([new_head as u8; 32]).into_string();
                        snapshot.reference.block.number_or_slot = new_head;
                    }
                    snapshot.history_gaps.clear();
                    model.publish(&queue, &mut snapshot);
                }
                Complete | Unknown(_) => {
                    let c = poll(&queue, now).unwrap();
                    let fault = if let Unknown(applied) = action {
                        Some(applied)
                    } else {
                        None
                    };
                    model.complete(&queue, &c, now, fault);
                    // A write that never reached disk can leave the previous lease intact.
                    now = c.lease_until_ms + 1;
                }
                Corrupt | Reopen | Revoke => {
                    let old = poll(&queue, now).unwrap();
                    {
                        let mut db = queue.db.lock().unwrap();
                        if matches!(action, Reopen) {
                            db.reopen().unwrap();
                        } else {
                            db.db
                                .put(KEY, if next() % 2 == 0 { b"null" } else { b"{bad" })
                                .unwrap();
                        }
                        if matches!(action, Revoke) {
                            db.revoke_local(snapshot.clone()).unwrap();
                            snapshot.reference.journal_seq += 1;
                            assert!(db.current().is_none());
                        }
                    }
                    if matches!(action, Revoke) {
                        assert!(queue.claim(now).unwrap().is_none());
                        assert!(queue.db.lock().unwrap().current().is_none());
                        model.publish(&queue, &mut snapshot);
                    }
                    let fresh = poll(&queue, now).unwrap();
                    assert_eq!(
                        queue.complete(&old, skipped_page(&old), now).unwrap_err().0,
                        "HISTORY_STALE_CLAIM"
                    );
                    queue.cancel(&fresh, now).unwrap();
                }
            }
            if let Some(c) = poll(&queue, now) {
                queue.cancel(&c, now).unwrap();
            }
            model.check(&queue, seed, false);
        }
        // Remove all inline declarations and lose the queue before restart.
        // Only the durable ledger and page evidence can account for the slots.
        snapshot.history_gaps.clear();
        model.publish(&queue, &mut snapshot);
        {
            let mut db = queue.db.lock().unwrap();
            db.db.put(KEY, b"null").unwrap();
            db.reopen().unwrap();
        }
        for _ in 0..16 {
            let Some(c) = poll(&queue, now) else { break };
            model.complete(&queue, &c, now, None);
        }
        assert!(poll(&queue, now).is_none());
        model.check(&queue, seed, true);
        drop(queue);
        std::fs::remove_dir_all(path).unwrap();
    }
}
