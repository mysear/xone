use super::*;

fn fixture(label: &str) -> (std::path::PathBuf, HistoryQueue, Snapshot) {
    let path = std::env::temp_dir().join(format!(
        "xone-history-recovery-{}-{label}",
        std::process::id()
    ));
    let mut snapshot = crate::owner_baseline::snapshot(1_000_000);
    snapshot.history_gaps.push(Gap {
        from: 4,
        to: 9,
        reason: "HEAD_FIRST".into(),
    });
    let registration = HistoryRegistration::new(
        &snapshot.reference.block.chain_key,
        "test-genesis",
        "rpc",
        true,
        HistoryLimits::default(),
    )
    .unwrap();
    let store = Store::open(
        &path,
        &snapshot.reference.owner_service,
        snapshot.reference.owner_assignment_version,
    )
    .unwrap();
    let queue = HistoryQueue::open(Arc::new(Mutex::new(store)), registration).unwrap();
    (path, queue, snapshot)
}

#[test]
fn recovery_corrupt_queue_replays_without_another_online_commit() {
    let (path, queue, snapshot) = fixture("corrupt");
    {
        let mut store = queue.db.lock().unwrap();
        store.db.put(KEY, b"null").unwrap();
        store.publish_baseline(snapshot.clone()).unwrap();
        assert_eq!(store.current(), Some(snapshot));
    }
    let claim = queue.claim(xone_observability::now_ms()).unwrap().unwrap();
    assert_eq!((claim.from, claim.to), (4, 9));
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_unknown_history_write_resumes_in_same_owner_session() {
    let (path, queue, snapshot) = fixture("uncertain");
    let session = {
        let mut store = queue.db.lock().unwrap();
        store.publish_baseline(snapshot.clone()).unwrap();
        store.history_uncertain = true;
        store.scope_session
    };
    let claim = queue.claim(xone_observability::now_ms()).unwrap().unwrap();
    assert_eq!((claim.from, claim.to), (4, 9));
    {
        let store = queue.db.lock().unwrap();
        assert!(!store.history_uncertain);
        assert_eq!(store.scope_session, session);
        assert_eq!(store.current(), Some(snapshot));
    }
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_reopen_preserves_history_uncertainty_and_backoff_until_reconcile() {
    let (path, queue, snapshot) = fixture("reopen-history-state");
    publish_kafka(&queue, &snapshot);
    let retry_at = std::time::Instant::now() + std::time::Duration::from_secs(60);
    {
        let mut db = queue.db.lock().unwrap();
        db.history_uncertain = true;
        db.history_retry_at = Some(retry_at);
        db.history_retries = 7;
        db.reopen().unwrap();
        assert!(db.history_uncertain);
        assert_eq!(db.history_retry_at, Some(retry_at));
        assert_eq!(db.history_retries, 7);
    }
    assert_eq!(
        queue.claim(xone_observability::now_ms()).unwrap_err().0,
        "HISTORY_REOPEN_REQUIRED"
    );
    {
        let mut db = queue.db.lock().unwrap();
        db.history_retry_at = None;
        reconcile_history(&mut db);
        assert!(!db.history_uncertain);
        assert_eq!(db.history_retry_at, None);
        assert_eq!(db.history_retries, 0);
    }
    assert!(queue.claim(xone_observability::now_ms()).unwrap().is_some());
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_releases_unknown_claim_before_its_original_lease_for_both_outcomes() {
    for applied in [false, true] {
        let (path, queue, snapshot) = fixture(if applied {
            "claim-applied"
        } else {
            "claim-lost"
        });
        publish_kafka(&queue, &snapshot);
        let now = xone_observability::now_ms();
        let old = queue.claim(now).unwrap().unwrap();
        let old_lease = old.lease_until_ms;
        queue.db.lock().unwrap().history_fail_write = Some(applied);
        assert_eq!(
            queue.renew(&old, now + 1).unwrap_err().0,
            "HISTORY_IO_OUTCOME_UNKNOWN"
        );
        {
            let mut db = queue.db.lock().unwrap();
            reconcile_history(&mut db);
            assert!(!db.history_uncertain);
        }
        assert!(
            now + 1 < old_lease,
            "the assertion must be within the old lease"
        );
        let fresh = queue.claim(now + 1).unwrap().unwrap();
        assert_eq!((fresh.from, fresh.to), (old.from, old.to));
        assert_ne!(fresh.attempt, old.attempt);
        drop(queue);
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[test]
fn claim_transitions_recheck_real_lease_after_encoding() {
    for operation in ["renew", "retry", "fact-budget", "cancel"] {
        let mut fenced = false;
        for attempt in 0..5 {
            let (path, queue, snapshot) = fixture(&format!("lease-fence-{operation}-{attempt}"));
            publish_kafka(&queue, &snapshot);
            let claim = queue.claim(xone_observability::now_ms()).unwrap().unwrap();
            let lease_until = xone_observability::now_ms() + 300;
            let mut claim = claim;
            claim.lease_until_ms = lease_until;
            {
                let db = queue.db.lock().unwrap();
                let mut state = read(&db).unwrap().unwrap();
                state.jobs.get_mut(&claim.id).unwrap().lease_until_ms = lease_until;
                db.db
                    .put(KEY, encode(&state, &queue.registration.limits).unwrap())
                    .unwrap();
            }
            let before_key = queue.db.lock().unwrap().db.get(KEY).unwrap().unwrap();
            let before_checkpoint = queue
                .db
                .lock()
                .unwrap()
                .db
                .get(CHECKPOINT_KEY)
                .unwrap();
            queue.db.lock().unwrap().history_save_delay =
                Some(std::time::Duration::from_millis(450));
            let now = xone_observability::now_ms();
            let result = match operation {
                "renew" => queue.renew(&claim, now).map(|_| ()),
                "retry" => queue.retry(&claim, now, "HISTORY_SOURCE_DEADLINE"),
                "fact-budget" => queue.retry(&claim, now, "HISTORY_FACT_BUDGET"),
                "cancel" => queue.cancel(&claim, now),
                _ => unreachable!(),
            };
            let delay_consumed = queue.db.lock().unwrap().history_save_delay.is_none();
            if result.as_ref().is_err_and(|e| e.0 == "HISTORY_STALE_CLAIM") && delay_consumed {
                assert_eq!(
                    queue.db.lock().unwrap().db.get(KEY).unwrap().unwrap(),
                    before_key,
                    "operation={operation} changed durable state"
                );
                assert_eq!(
                    queue.db.lock().unwrap().db.get(CHECKPOINT_KEY).unwrap(),
                    before_checkpoint,
                    "operation={operation} changed checkpoint"
                );
                fenced = true;
                drop(queue);
                std::fs::remove_dir_all(path).unwrap();
                break;
            }
            assert!(
                result.as_ref().is_err_and(|e| e.0 == "HISTORY_STALE_CLAIM")
                    && !delay_consumed,
                "operation={operation} attempt={attempt} did not fail before the lease fence"
            );
            drop(queue);
            std::fs::remove_dir_all(path).unwrap();
        }
        assert!(fenced, "operation={operation} never reached the durable lease fence");

        let (path, queue, snapshot) = fixture(&format!("lease-fence-control-{operation}"));
        publish_kafka(&queue, &snapshot);
        let claimed = queue.claim(xone_observability::now_ms()).unwrap().unwrap();
        let lease_until = xone_observability::now_ms() + 60_000;
        let mut claim = claimed;
        claim.lease_until_ms = lease_until;
        {
            let db = queue.db.lock().unwrap();
            let mut state = read(&db).unwrap().unwrap();
            state.jobs.get_mut(&claim.id).unwrap().lease_until_ms = lease_until;
            db.db
                .put(KEY, encode(&state, &queue.registration.limits).unwrap())
                .unwrap();
        }
        queue.db.lock().unwrap().history_save_delay =
            Some(std::time::Duration::from_millis(450));
        let before_key = queue.db.lock().unwrap().db.get(KEY).unwrap().unwrap();
        let result = match operation {
            "renew" => queue.renew(&claim, xone_observability::now_ms()).map(|_| ()),
            "retry" => queue.retry(&claim, xone_observability::now_ms(), "HISTORY_SOURCE_DEADLINE"),
            "fact-budget" => queue.retry(&claim, xone_observability::now_ms(), "HISTORY_FACT_BUDGET"),
            "cancel" => queue.cancel(&claim, xone_observability::now_ms()),
            _ => unreachable!(),
        };
        assert!(result.is_ok(), "operation={operation} control failed: {result:?}");
        assert!(queue.db.lock().unwrap().history_save_delay.is_none());
        assert_ne!(queue.db.lock().unwrap().db.get(KEY).unwrap().unwrap(), before_key);
        drop(queue);
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[test]
fn recovery_fences_every_old_claim_operation_after_unknown_write() {
    for applied in [false, true] {
        for operation in ["renew", "cancel", "complete"] {
            let label = format!("stale-{applied}-{operation}");
            let (path, queue, snapshot) = fixture(&label);
            publish_kafka(&queue, &snapshot);
            let now = xone_observability::now_ms();
            let old = queue.claim(now).unwrap().unwrap();
            queue.db.lock().unwrap().history_fail_write = Some(applied);
            assert_eq!(
                queue.renew(&old, now + 1).unwrap_err().0,
                "HISTORY_IO_OUTCOME_UNKNOWN"
            );
            {
                let mut db = queue.db.lock().unwrap();
                reconcile_history(&mut db);
                assert!(!db.history_uncertain);
            }
            let fresh = queue.claim(now + 2).unwrap().unwrap();
            assert_ne!(
                fresh.epoch, old.epoch,
                "reconciliation must advance the claim epoch"
            );
            let error = match operation {
                "renew" => queue.renew(&old, now + 2).unwrap_err(),
                "cancel" => queue.cancel(&old, now + 2).unwrap_err(),
                "complete" => queue
                    .complete(
                        &old,
                        super::recovery_model_tests::skipped_page(&old),
                        now + 2,
                    )
                    .unwrap_err(),
                _ => unreachable!(),
            };
            assert_eq!(error.0, "HISTORY_STALE_CLAIM");
            let status = queue.status().unwrap();
            assert_eq!(status.records, 0, "stale {operation} must not write a page");
            assert!(status.covered_ranges.is_empty());
            queue.cancel(&fresh, now + 2).unwrap();
            drop(queue);
            std::fs::remove_dir_all(path).unwrap();
        }
    }
}

#[test]
fn recovery_rebuilds_a_local_tail_from_checkpoint_without_ledger_rows() {
    let (path, queue, first) = fixture("local-tail-checkpoint");
    let mut initial = first.clone();
    initial.history_gaps.clear();
    publish_kafka(&queue, &initial);
    let mut advanced = initial.clone();
    advanced.reference.journal_seq += 1;
    advanced.reference.online_generation += 1;
    advanced.reference.block.number_or_slot += 6;
    advanced.reference.block.parent_hash = advanced.reference.block.hash.clone();
    advanced.reference.block.hash = bs58::encode([106; 32]).into_string();
    advanced.history_gaps.clear();
    publish_kafka(&queue, &advanced);
    let now = xone_observability::now_ms();
    let old = queue.claim(now).unwrap().unwrap();
    assert_eq!((old.from, old.to), (100, 105));
    // Keep the current persisted head equal to the tail job's bound head.
    // Recovery must therefore rely on the checkpoint's pending interval,
    // rather than inventing a fresh continuous tail from a newer snapshot.
    let mut same_head = advanced.clone();
    same_head.reference.journal_seq += 1;
    same_head.reference.online_generation += 1;
    publish_kafka(&queue, &same_head);
    queue.db.lock().unwrap().db.put(KEY, b"null").unwrap();

    let mut completed = std::collections::BTreeSet::new();
    for _ in 0..8 {
        let Some(claim) = queue.claim(now + 1).unwrap() else {
            break;
        };
        completed.extend(claim.from..=claim.to);
        queue
            .complete(
                &claim,
                super::recovery_model_tests::skipped_page(&claim),
                now + 1,
            )
            .unwrap();
    }
    assert_eq!(completed, (100..=105).collect());
    assert!(queue.claim(now + 2).unwrap().is_none());
    let status = queue.status().unwrap();
    let covered: std::collections::BTreeSet<_> = status
        .covered_ranges
        .iter()
        .flat_map(|range| range.from..=range.to)
        .collect();
    assert_eq!(covered, completed);
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

fn publish_kafka(queue: &HistoryQueue, snapshot: &Snapshot) {
    use xone_kafka_transport::{Cursor, Unit};
    let mut db = queue.db.lock().unwrap();
    db.prepare(&Unit {
        kind: "ONLINE_BASELINE_COMMIT".into(),
        snapshot: snapshot.clone(),
        normalized_facts: None,
    })
    .unwrap();
    db.apply_prepared(Cursor {
        topic: "test.history-recovery".into(),
        partition: 0,
        offset: snapshot.reference.journal_seq as i64,
    })
    .unwrap();
}

#[test]
fn recovery_replays_unpinned_ledger_after_encoding_failure_and_restart() {
    let (path, queue, mut snapshot) = fixture("encoding");
    // Make the header alone exceed the queue budget, even with no jobs.
    {
        let mut db = queue.db.lock().unwrap();
        let reg = db.history_registration.as_mut().unwrap();
        reg.limits.max_queue_bytes = 4096;
        reg.genesis_hash = "g".repeat(4096);
    }
    publish_kafka(&queue, &snapshot);
    {
        let mut store = queue.db.lock().unwrap();
        assert_eq!(&*store.db.get(KEY).unwrap().unwrap(), REPAIR_ENCODING);
        assert_eq!(store.current(), Some(snapshot.clone()));
        store.reopen().unwrap();
        store.history_registration = Some(queue.registration.clone());
    }
    snapshot.reference.journal_seq += 1;
    snapshot.reference.online_generation += 1;
    snapshot.history_gaps.clear();
    publish_kafka(&queue, &snapshot);
    assert_eq!(
        queue.status().unwrap_err().0,
        "HISTORY_ENCODING_REBUILD_PENDING"
    );
    assert!(queue.claim(1000).unwrap().is_none());
    let status = queue.status().unwrap();
    assert!(status.gap_sync_pending);
    assert_eq!(status.source_status, "REBUILD_PENDING");
    assert_eq!(status.last_error, "HISTORY_REBUILD_PENDING");
    assert_eq!(status.backlog_slots, None);
    assert!(crate::store::index_pending(
        &mut queue.db.lock().unwrap(),
        &queue.registration.chain_key
    )
    .unwrap());
    let c = queue.claim(1000).unwrap().unwrap();
    assert_eq!((c.from, c.to), (4, 9));
    assert!(!queue.status().unwrap().gap_sync_pending);
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_diagnostics_replace_only_corrupt_values_and_fence_identical_claims() {
    let (path, queue, snapshot) = fixture("diagnostics");
    let now = xone_observability::now_ms();
    queue.db.lock().unwrap().publish_baseline(snapshot).unwrap();
    let mut old = queue.claim(now).unwrap().unwrap();
    for bad in [vec![0xff; MAX_DIAGNOSTIC_BYTES + 1], b"null".to_vec()] {
        queue.db.lock().unwrap().db.put(KEY, &bad).unwrap();
        let new = queue.claim(now).unwrap().unwrap();
        assert_eq!(
            (new.id.as_str(), new.attempt),
            (old.id.as_str(), old.attempt)
        );
        assert_eq!(new.lease_until_ms, old.lease_until_ms);
        assert_ne!(new.epoch, old.epoch);
        assert_eq!(
            queue.cancel(&old, now).unwrap_err().0,
            "HISTORY_STALE_CLAIM"
        );
        assert_eq!(
            queue
                .db
                .lock()
                .unwrap()
                .db
                .get(DIAGNOSTIC_KEY)
                .unwrap()
                .unwrap(),
            bad[..bad.len().min(MAX_DIAGNOSTIC_BYTES)]
        );
        old = new;
    }
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_read_error_keeps_queue_untouched_and_observes_revocation() {
    let (path, queue, snapshot) = fixture("read");
    {
        let mut db = queue.db.lock().unwrap();
        db.publish_baseline(snapshot.clone()).unwrap();
        let old = db.db.get(KEY).unwrap();
        db.history_fail_read = true;
        db.revoke_local(snapshot).unwrap();
        assert_eq!(db.db.get(KEY).unwrap(), old);
        assert_eq!(db.db.get(DIAGNOSTIC_KEY).unwrap(), None);
        assert!(db.current().is_none());
    }
    assert_eq!(queue.claim(1000).unwrap_err().0, "HISTORY_READ");
    assert_eq!(queue.status().unwrap_err().0, "HISTORY_READ_RETRY_PENDING");
    queue.db.lock().unwrap().history_fail_read = false;
    assert!(queue.claim(1000).unwrap().is_none());
    assert!(queue.status().unwrap().revoked);
    assert!(queue
        .db
        .lock()
        .unwrap()
        .db
        .get(DIAGNOSTIC_KEY)
        .unwrap()
        .is_none());
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_uncertain_write_honors_retry_deadline_and_durable_pause() {
    let (path, queue, snapshot) = fixture("pause");
    publish_kafka(&queue, &snapshot);
    let (head, session) = {
        let mut db = queue.db.lock().unwrap();
        db.set_authority_deadline(std::time::Instant::now() + std::time::Duration::from_secs(60));
        db.history_fail_write = Some(true);
        (db.bootstrap_head().unwrap(), db.scope_session)
    };
    assert_eq!(
        queue.set_paused(true).unwrap_err().0,
        "HISTORY_IO_OUTCOME_UNKNOWN"
    );
    {
        let mut db = queue.db.lock().unwrap();
        db.history_fail_read = true;
        reconcile_history(&mut db);
        assert!(db.history_uncertain);
        assert_eq!(db.history_retries, 1);
        assert!(db.history_retry_at.is_some());
        db.history_fail_read = false;
        db.history_retry_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
        reconcile_history(&mut db);
        assert!(db.history_uncertain);
        assert_eq!(db.history_retries, 1);
    }
    assert_eq!(queue.status().unwrap_err().0, "HISTORY_REOPEN_REQUIRED");
    queue.db.lock().unwrap().history_retry_at = None;
    assert!(queue.claim(1000).unwrap().is_none());
    assert!(queue.status().unwrap().paused);
    {
        let db = queue.db.lock().unwrap();
        assert_eq!(db.bootstrap_head().unwrap(), head);
        assert_eq!(db.scope_session, session);
        db.check_open_session(session).unwrap();
        assert!(!db.history_uncertain);
        db.db.put(KEY, b"bad").unwrap();
    }
    assert!(queue.claim(1000).unwrap().is_none());
    assert!(queue.status().unwrap().paused);
    queue.set_paused(false).unwrap();
    assert!(queue.claim(1000).unwrap().is_some());
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_sparse_budget_is_not_a_contiguous_tail() {
    for (label, maximum) in [("sparse-jobs", 1), ("sparse-bytes", 128)] {
        let (path, queue, mut snapshot) = fixture(label);
        let mut registration = queue.registration.clone();
        registration.limits.max_jobs = maximum;
        registration.limits.max_queue_bytes = 4096;
        let registered = HistoryQueue::open(queue.db.clone(), registration).unwrap();
        drop(queue);
        let queue = registered;
        snapshot.history_gaps = (1..=31)
            .step_by(2)
            .map(|slot| Gap {
                from: slot,
                to: slot,
                reason: "SPARSE".into(),
            })
            .collect();
        queue.db.lock().unwrap().db.put(KEY, b"null").unwrap();
        publish_kafka(&queue, &snapshot);
        assert!(crate::store::index_pending(
            &mut queue.db.lock().unwrap(),
            &queue.registration.chain_key
        )
        .unwrap());
        let c = queue.claim(1000).unwrap().unwrap();
        assert_eq!((c.from, c.to), (1, 1));
        let state = queue.status().unwrap();
        assert!(state.gap_sync_pending);
        assert_eq!(state.next_tail_to_enqueue, 100);
        assert!(state
            .missing_ranges
            .iter()
            .all(|r| r.from == r.to && r.from % 2 == 1));
        drop(queue);
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[test]
fn checkpoint_write_amplification_is_measured_at_typical_and_near_limit_states() {
    use rocksdb::WriteBatch;
    use std::time::Instant;

    let (path, queue, snapshot) = fixture("checkpoint-amplification");
    queue.db.lock().unwrap().publish_baseline(snapshot).unwrap();
    let db = queue.db.lock().unwrap();
    let typical = read(&db).unwrap().unwrap();
    let limits = queue.registration.limits.clone();
    let mut near_limit = typical.clone();
    near_limit.jobs.clear();
    near_limit.covered.clear();
    near_limit.head.slot = 2_000;
    near_limit.tail_from = near_limit.head.slot;
    let sparse = (1..=(limits.max_jobs as u64 * 2))
        .step_by(2)
        .map(|slot| Gap {
            from: slot,
            to: slot,
            reason: "AMPLIFICATION".into(),
        })
        .collect::<Vec<_>>();
    add_ranges(&mut near_limit, &sparse, &limits).unwrap();

    let measure = |state: &State| {
        let rounds = 32;
        let mut plain_bytes = 0usize;
        let mut checkpoint_bytes = 0usize;
        let mut plain_time = std::time::Duration::ZERO;
        let mut checkpoint_time = std::time::Duration::ZERO;
        for _ in 0..rounds {
            let started = Instant::now();
            let encoded = encode(state, &limits).unwrap();
            let mut plain = WriteBatch::default();
            plain.put(KEY, &encoded);
            plain_bytes += plain.data().len();
            plain_time += started.elapsed();

            let started = Instant::now();
            let encoded = encode(state, &limits).unwrap();
            let mut with_checkpoint = WriteBatch::default();
            with_checkpoint.put(KEY, &encoded);
            let mut copy = state.clone();
            checkpoint(&mut with_checkpoint, &mut copy).unwrap();
            checkpoint_bytes += with_checkpoint.data().len();
            checkpoint_time += started.elapsed();
        }
        (
            plain_bytes / rounds,
            checkpoint_bytes / rounds,
            plain_time,
            checkpoint_time,
        )
    };

    let (typical_plain, typical_checkpoint, typical_plain_time, typical_checkpoint_time) =
        measure(&typical);
    let (near_plain, near_checkpoint, near_plain_time, near_checkpoint_time) = measure(&near_limit);
    eprintln!(
        "checkpoint amplification typical bytes={typical_plain}->{typical_checkpoint} time={:?}->{:?}; near_limit bytes={near_plain}->{near_checkpoint} time={:?}->{:?}",
        typical_plain_time / 32,
        typical_checkpoint_time / 32,
        near_plain_time / 32,
        near_checkpoint_time / 32,
    );
    assert!(typical_plain > 0 && near_plain > 0);
    assert!(typical_checkpoint >= typical_plain);
    assert!(near_checkpoint >= near_plain);
    let checkpoint_before = db.db.get(CHECKPOINT_KEY).unwrap();
    drop(db);
    let claim = queue.claim(xone_observability::now_ms()).unwrap().unwrap();
    let checkpoint_after = queue.db.lock().unwrap().db.get(CHECKPOINT_KEY).unwrap();
    assert_eq!(
        checkpoint_after, checkpoint_before,
        "lease-only claim must not rewrite the checkpoint"
    );
    queue.cancel(&claim, xone_observability::now_ms()).unwrap();
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_legacy_inventory_resumes_after_reopen_without_reusing_page_keys() {
    let (path, queue, snapshot) = fixture("legacy");
    {
        let mut db = queue.db.lock().unwrap();
        db.publish_baseline(snapshot).unwrap();
        let dataset = hash(&read(&db).unwrap().unwrap().dataset).unwrap();
        let mut batch = WriteBatch::default();
        // Legacy page bodies are opaque to quota accounting. Their ranges
        // cannot be trusted as coverage under the rebuilt revision.
        for slot in 1..=65u64 {
            let prefix = if slot == 65 {
                ARCHIVE_PREFIX
            } else {
                PAGE_PREFIX
            };
            let key = format!("{prefix}{dataset}/{:020}/{slot:020}-{slot:020}", 7);
            batch.put(key, b"x");
        }
        batch.delete(CHECKPOINT_KEY);
        batch.put(KEY, b"null");
        db.db.write(batch).unwrap();
    }
    let first = queue.claim(1000).unwrap().unwrap();
    assert_eq!((first.canonical_revision, first.from, first.to), (8, 4, 9));
    // The bounded worker may have advanced the rebuild epoch while admitting
    // this first claim. Its stale result must be fenced after restart.
    queue.db.lock().unwrap().reopen().unwrap();
    let c = queue.claim(1000).unwrap().unwrap();
    assert_eq!((c.canonical_revision, c.from, c.to), (8, 4, 9));
    let status = queue.status().unwrap();
    assert_eq!(
        (
            status.records,
            status.local_records,
            status.archived_records
        ),
        (65, 64, 1)
    );
    assert_eq!(status.bytes, 65);
    assert!(status.covered_ranges.is_empty());
    assert!(queue
        .db
        .lock()
        .unwrap()
        .db
        .get(INVENTORY_KEY)
        .unwrap()
        .is_none());
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn recovery_ledger_alone_handles_sparse_pages_and_a_lower_head() {
    let (path, initial, mut snapshot) = fixture("ledger-only");
    let mut registration = initial.registration.clone();
    registration.limits.max_jobs = 2;
    registration.limits.page_slots = 1;
    let queue = HistoryQueue::open(initial.db.clone(), registration).unwrap();
    drop(initial);
    let gap = |from, to| Gap {
        from,
        to,
        reason: "SPARSE".into(),
    };
    snapshot.reference.block.number_or_slot = 200;
    snapshot.history_gaps = vec![gap(98, 102), gap(120, 121)];
    snapshot
        .history_gaps
        .extend((1..=33).step_by(2).map(|slot| gap(slot, slot)));
    publish_kafka(&queue, &snapshot);
    {
        let mut db = queue.db.lock().unwrap();
        assert!(crate::store::index_pending(&mut db, &queue.registration.chain_key).unwrap());
        db.db.delete(CHECKPOINT_KEY).unwrap();
        db.db.put(KEY, b"null").unwrap();
    }
    snapshot.reference.block.number_or_slot = 100;
    snapshot.reference.journal_seq += 1;
    snapshot.reference.online_generation += 1;
    snapshot.history_gaps.clear();
    publish_kafka(&queue, &snapshot);
    let mut expected: BTreeSet<u64> = (1..=33).step_by(2).chain([98, 99]).collect();
    let now = xone_observability::now_ms();
    for _ in 0..24 {
        if expected.is_empty() {
            break;
        }
        let Some(c) = queue.claim(now).unwrap() else {
            continue;
        };
        assert_eq!(c.from, c.to);
        assert!(
            expected.remove(&c.from),
            "unexpected or repeated slot {}",
            c.from
        );
        queue
            .complete(&c, super::recovery_model_tests::skipped_page(&c), now)
            .unwrap();
    }
    assert!(expected.is_empty(), "missing slots {expected:?}");
    assert!(queue.claim(now).unwrap().is_none());
    assert!(queue.status().unwrap().gap_sync_pending);
    queue.db.lock().unwrap().reopen().unwrap();
    snapshot.reference.block.number_or_slot = 122;
    snapshot.reference.journal_seq += 1;
    snapshot.reference.online_generation += 1;
    publish_kafka(&queue, &snapshot);
    assert_eq!(queue.claim(now).unwrap().unwrap().from, 100);
    let status = queue.status().unwrap();
    assert!(status.gap_sync_pending);
    let missing: Vec<_> = status
        .missing_ranges
        .iter()
        .flat_map(|r| r.from..=r.to)
        .collect();
    assert_eq!(missing, (100..122).collect::<Vec<_>>());
    drop(queue);
    std::fs::remove_dir_all(path).unwrap();
}
