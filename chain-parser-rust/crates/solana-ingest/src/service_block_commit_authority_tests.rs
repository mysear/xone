//! Run with an empty single-partition topic and a disposable authority DB.
use super::*;
use std::sync::atomic::AtomicUsize;
use xone_kafka_transport::{tail, KafkaProducer};

const TOPIC: &str = "test.rust-solana-blocks";

fn configure(cfg: &mut ConfigSnapshot, chain: &Chain) {
    let dsn_path = std::env::var("XONE_AUTHORITY_TEST_DSN_FILE").unwrap();
    cfg.control_dsn = std::fs::read_to_string(&dsn_path).unwrap().trim().into();
    let control = &mut cfg.config.control;
    control.dsn_file = dsn_path;
    control.backend = "postgres".into();
    control.instance_id = format!("block-owner-{}", std::process::id());
    control.lease_ttl_ms = 120_000;
    control.renewal_ms = 2_000;
    control.min_commit_remaining_ms = 7_000;
    cfg.config.history.enabled = false;
    let journal = &mut cfg.config.journal;
    journal.request_timeout_ms = 30_000;
    journal.transport = "kafka".into();
    journal.kafka.brokers = vec![std::env::var("XONE_AUTHORITY_TEST_BROKER").unwrap()];
    journal.kafka.topics.insert(chain.key.clone(), TOPIC.into());
    journal.kafka.transaction_timeout_ms = 4_000;
}

async fn committed(parser: &Parser) -> (Unit, Cursor) {
    let cfg = parser.config.clone();
    tokio::task::spawn_blocking(move || {
        let j = &cfg.config.journal;
        let (unit, cursor) = tail(
            &j.kafka.brokers,
            TOPIC,
            j.max_payload_bytes,
            512,
            Duration::from_secs(5),
        )
        .unwrap();
        (unit.unwrap(), cursor)
    })
    .await
    .unwrap()
}

// As in service_writer_recovery_tests, leave a real committed transaction
// without handing its result to the previous Writer. Only replay can resolve it.
async fn commit_without_ack(parser: &Parser, unit: Unit) -> Cursor {
    let cfg = parser.config.clone();
    tokio::task::spawn_blocking(move || {
        let kafka = &cfg.config.journal.kafka;
        let connection = kafka.connection(&cfg.root).unwrap();
        let mut producer = KafkaProducer::open_with_connection(
            &connection,
            TOPIC,
            &format!("xone.canonical.{}", unit.snapshot.reference.block.chain_key),
            kafka.chunk_bytes,
            cfg.config.journal.max_payload_bytes,
            Duration::from_millis(kafka.transaction_timeout_ms),
        )
        .unwrap();
        producer.observe_topic_id().unwrap();
        producer.publish(&unit, || Ok(())).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "isolated XONE_AUTHORITY_TEST_DSN_FILE and XONE_AUTHORITY_TEST_BROKER, empty test.rust-solana-blocks"]
async fn block_callbacks_projection_reopen_and_revocation_retry() {
    let banks = Banks::new("block-authority", true, configure);
    let parser = &banks.parser;
    let chain = &banks.chain;
    let cfg = &parser.config;
    let secret = cfg.control_secret_path();
    let pg = Postgres::open(
        &cfg.control_dsn,
        cfg.config.control.allow_plaintext_development,
        secret.parent().unwrap(),
    )
    .await
    .unwrap();
    assert!(parser.control.set(pg.clone()).is_ok());
    let actor = parser.chain_actors[&chain.key].lock().await;
    let mut old = banks.commit(100, 99, &[], false).await.unwrap();
    assert_eq!(committed(parser).await.0.kind, "ONLINE_BASELINE_COMMIT");
    let mut previous_position = banks.durable_cursor();
    for slot in 101..=103 {
        let next = banks.commit(slot, slot - 1, &[], false).await.unwrap();
        let (tail, cursor) = committed(parser).await;
        assert_eq!(tail.kind, "BLOCK_COMMIT");
        assert_eq!(tail.snapshot, next);
        assert_eq!(banks.store().bootstrap_head().unwrap().1, cursor);
        assert!(cursor.offset > previous_position.offset + 1);
        previous_position = cursor;
        assert_eq!(
            next.reference.online_generation,
            old.reference.online_generation
        );
        assert_eq!(next.reference.journal_seq, old.reference.journal_seq + 1);
        let lease = parser.writers[&chain.key]
            .lock()
            .await
            .as_ref()
            .unwrap()
            .lease
            .clone();
        assert_eq!(lease.journal_seq, next.reference.journal_seq);
        pg.check_committed_reference(&lease, &next.reference)
            .await
            .unwrap();
        old = next;
    }

    for failure in ["callback", "unknown", "projection", "before_apply"] {
        let committed_before = banks.durable_cursor();
        let parent = old.reference.block.number_or_slot;
        let (mut next, _) = banks.bank(parent + 1, parent);
        let mut guard = parser.writers[&chain.key].lock().await;
        let active = guard.as_mut().unwrap();
        active.stamp_block(cfg, &old.reference, &mut next).unwrap();
        let unit = Unit {
            kind: "BLOCK_COMMIT".into(),
            snapshot: next.clone(),
            normalized_facts: None,
        };
        assert_eq!(
            active.publish(&pg, cfg, unit.clone()).await.unwrap_err().0,
            "CONTROL_COMMIT_FENCE_MISMATCH"
        );
        crate::owner_scope::prepare_test_scope(
            parser.stores[&chain.key].clone(),
            &unit,
            &Cursor {
                topic: TOPIC.into(),
                partition: 0,
                offset: ((parent + 1 - 99) * 7) as i64,
            },
        )
        .unwrap();
        if failure == "unknown" {
            commit_without_ack(parser, unit).await;
        } else {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let control = pg.clone();
            let lease = active.lease.clone();
            let runtime = tokio::runtime::Handle::current();
            let result = active
                .publish_block_guarded(
                    &pg,
                    cfg,
                    unit,
                    old.reference.clone(),
                    |_| Ok(()),
                    move |_| {
                        if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                            if failure == "callback" {
                                return Err(err("TEST_ABORT_BEFORE_COMMIT"));
                            }
                            if failure == "projection" {
                                // Expire the lease after the final check. The real
                                // PG projection must fail even though EndTxn succeeds.
                                runtime.block_on(control.release(&lease))?;
                            }
                        }
                        Ok(())
                    },
                )
                .await;
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            match failure {
                "callback" => assert_eq!(result.unwrap_err().0, "TEST_ABORT_BEFORE_COMMIT"),
                "projection" => assert!(result.is_err()),
                _ => assert_eq!(result.unwrap(), committed(parser).await.1),
            }
        }
        let projected = failure == "before_apply";
        if projected {
            pg.check_committed_reference(&active.lease, &next.reference)
                .await
                .unwrap();
            assert_eq!(banks.durable_cursor(), committed_before);
        }
        let expected_floor = if projected {
            &next.reference
        } else {
            &old.reference
        };
        assert_eq!(active.committed_floor(), Some(expected_floor));
        assert_eq!(active.lease.journal_seq, expected_floor.journal_seq);
        drop(guard);
        let expected = if failure == "callback" { &old } else { &next };
        let (actual, cursor) = committed(parser).await;
        assert_eq!(&actual.snapshot, expected);
        if failure == "callback" {
            assert_eq!(cursor, committed_before);
        } else {
            assert!(cursor.offset > committed_before.offset);
        }
        {
            let mut db = banks.store();
            assert_eq!(db.persisted_snapshot().unwrap().as_ref(), Some(&old));
            assert_eq!(db.prepared().unwrap().unwrap().snapshot, next);
            db.mark_uncertain();
            assert!(db.current().is_none());
        }
        parser.recover_prepared_owner(chain, false).await.unwrap();
        assert_eq!(banks.durable_cursor(), cursor);
        if projected {
            // A second recovery observes the deleted prepare, even with the
            // same committed tail and no new local publication in between.
            parser.recover_prepared_owner(chain, false).await.unwrap();
            assert_eq!(banks.durable_cursor(), cursor);
        }
        {
            let db = banks.store();
            assert_eq!(db.persisted_snapshot().unwrap().as_ref(), Some(expected));
            assert!(db.current().is_none());
            assert!(db.prepared().unwrap().is_none());
        }
        assert_eq!(committed(parser).await.1, cursor);
        let resumed = banks
            .commit(parent + 2, parent + 1, &[], false)
            .await
            .unwrap();
        assert_eq!(committed(parser).await.0.kind, "ONLINE_BASELINE_COMMIT");
        assert_eq!(
            resumed.reference.journal_seq,
            expected.reference.journal_seq + 1
        );
        assert!(resumed.reference.online_generation > old.reference.online_generation);
        old = resumed;
    }

    for scenario in ["live", "prepared", "committed"] {
        let slot = old.reference.block.number_or_slot + 1;
        let block = banks.commit(slot, slot - 1, &[], false).await.unwrap();
        assert_eq!(committed(parser).await.0.kind, "BLOCK_COMMIT");
        let revoke = parser.writers[&chain.key]
            .lock()
            .await
            .as_ref()
            .unwrap()
            .revocation(&block)
            .unwrap();
        if scenario == "live" {
            parser.revoke_scope(chain).await.unwrap();
        } else {
            banks.store().prepare(&revoke).unwrap();
            let committed_cursor = if scenario == "committed" {
                Some(commit_without_ack(parser, revoke.clone()).await)
            } else {
                None
            };
            parser.recover_revocation(chain).await.unwrap();
            if let Some(cursor) = committed_cursor {
                assert_eq!(committed(parser).await.1, cursor);
            }
        }
        assert!(banks.store().current().is_none());
        assert!(banks.store().prepared().unwrap().is_none());
        assert_eq!(
            banks.store().persisted_snapshot().unwrap().as_ref(),
            Some(&revoke.snapshot)
        );
        let (actual, _) = committed(parser).await;
        assert_eq!(actual.kind, "ONLINE_SCOPE_REVOKED");
        assert_eq!(actual.snapshot, revoke.snapshot);
        old = banks.commit(slot + 1, slot, &[], false).await.unwrap();
        assert_eq!(committed(parser).await.0.kind, "ONLINE_BASELINE_COMMIT");
        assert_eq!(
            old.reference.journal_seq,
            revoke.snapshot.reference.journal_seq + 1
        );
        assert!(old.reference.online_generation > block.reference.online_generation);
    }
    drop(actor);
    banks.close().await;
}
