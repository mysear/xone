use super::*;

// Provision these two single-partition topics in the disposable authority-test
// broker. The runner tears down that broker and its topics after the test.
const BAD_TOPIC: &str = "test.rust-startup-post-open-a";
const GOOD_TOPIC: &str = "test.rust-startup-post-open-b";
// Provision both topics for the finalized takeover test. The second must be
// empty and represents a configuration pointing to a different topic.
const FINALIZED_TAKEOVER_TOPIC: &str = "test.rust-finalized-rpc-takeover";
const EMPTY_REPLACEMENT_TOPIC: &str = "test.rust-replacement-cold";
const OLD_GENERATION_REVOCATION_TOPIC: &str = "test.rust-old-generation-revocation";
const BASELINE_PAYLOAD_TOPIC: &str = "test.rust-baseline-payload-capacity";

fn configure_authority(cfg: &mut ConfigSnapshot, instance: String, topics: &[(&Chain, &str)]) {
    let dsn_path =
        std::env::var("XONE_AUTHORITY_TEST_DSN_FILE").expect("isolated PG DSN file required");
    let broker = std::env::var("XONE_AUTHORITY_TEST_BROKER").expect("isolated Kafka required");
    cfg.control_dsn = std::fs::read_to_string(&dsn_path)
        .expect("test DSN unavailable")
        .trim()
        .into();
    cfg.config.control.dsn_file = dsn_path;
    cfg.config.control.backend = "postgres".into();
    cfg.config.control.instance_id = instance;
    cfg.config.control.lease_ttl_ms = 120_000;
    cfg.config.control.renewal_ms = 2_000;
    cfg.config.control.min_commit_remaining_ms = 7_000;
    cfg.config.journal.transport = "kafka".into();
    cfg.config.journal.kafka.brokers = vec![broker];
    cfg.config.journal.kafka.topics = topics
        .iter()
        .map(|(chain, topic)| (chain.key.clone(), (*topic).into()))
        .collect();
    cfg.config.journal.kafka.transaction_timeout_ms = 4_000;
}

async fn takeover_unit(parser: &Parser, topic: &'static str) -> Option<Unit> {
    let brokers = parser.config.config.journal.kafka.brokers.clone();
    let max_bytes = parser.config.config.journal.max_payload_bytes;
    tokio::task::spawn_blocking(move || {
        let (latest, _) =
            xone_kafka_transport::tail(&brokers, topic, max_bytes, 128, Duration::from_secs(5))
                .unwrap();
        latest
    })
    .await
    .unwrap()
}

async fn takeover_tail(parser: &Parser, topic: &'static str) -> Option<SnapshotRef> {
    takeover_unit(parser, topic)
        .await
        .map(|unit| unit.snapshot.reference)
}

async fn finalized_takeover_tail(parser: &Parser) -> SnapshotRef {
    takeover_tail(parser, FINALIZED_TAKEOVER_TOPIC)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Kafka with test.rust-baseline-payload-capacity"]
async fn oversized_baseline_leaves_authority_and_prepared_state_unchanged() {
    let (chain, rpc_source, rpc) = provider("baseline-payload-capacity", 0, 70).await;
    let (seed_config, seed_path) = configuration(vec![chain.clone()]);
    let seed = Parser::new(seed_config).unwrap();
    seed.start().await.unwrap();
    let valid = seed.current(&chain.key).unwrap();
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    configure_authority(&mut cfg, "baseline-payload-capacity".into(), &[(&chain, BASELINE_PAYLOAD_TOPIC)]);
    cfg.config.journal.request_timeout_ms = 30_000;
    cfg.config.startup.max_baseline_age_ms = 120_000;
    let cursor = xone_kafka_transport::Cursor { topic: BASELINE_PAYLOAD_TOPIC.into(), partition: 0, offset: i64::MAX };
    let bootstrap_size = xone_kafka_transport::encode_bootstrap(&xone_kafka_transport::Bootstrap {
        snapshot: valid.clone(), cursor,
    }).unwrap().len();
    let limit = bootstrap_size.max(4 << 10) + 512;
    let gap_end = 200 + (limit / 8) as u64 * 2;
    rpc_source.slot.store(101, Ordering::Release);
    seed.reanchor(&chain, false).await.unwrap();
    let next_snapshot = seed.current(&chain.key).unwrap();
    rpc_source.slot.store(gap_end + 1, Ordering::Release);
    seed.reanchor(&chain, false).await.unwrap();
    let mut oversized = seed.current(&chain.key).unwrap();
    oversized.history_gaps = (200..=gap_end).step_by(2).map(|slot| Gap {
        from: slot, to: slot, reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    }).collect();
    seed.close().await;
    drop(seed);
    rpc.abort();
    let _ = rpc.await;

    cfg.config.journal.max_payload_bytes = limit;
    let input = Arc::new(Mutex::new(valid.clone()));
    let submitted = input.clone();
    let parser = Parser::with_source(cfg, Some(Arc::new(move |_| Ok(submitted.lock().unwrap().clone())))).unwrap();
    parser.start().await.unwrap();
    let actor = parser.chain_actors[&chain.key].lock().await;
    let first = parser.current(&chain.key).unwrap();
    let pg = parser.control.get().unwrap();
    let lease = parser.writers[&chain.key].lock().await.as_ref().unwrap().lease.clone();
    let before = pg.renew(&lease, 120_000).await.unwrap();
    assert_eq!(before.journal_seq, first.reference.journal_seq);
    let committed = takeover_unit(&parser, BASELINE_PAYLOAD_TOPIC).await.unwrap();
    assert_eq!(committed.snapshot, first);

    *input.lock().unwrap() = oversized;
    assert_eq!(parser.reanchor_locked(&chain, false).await.unwrap_err().0, "JOURNAL_UNIT_LIMIT");
    let after = pg.renew(&lease, 120_000).await.unwrap();
    assert_eq!(after.writer_epoch, before.writer_epoch);
    assert_eq!(after.generation, before.generation);
    assert_eq!(after.canonical_epoch, before.canonical_epoch);
    assert_eq!(after.journal_seq, before.journal_seq);
    assert!(parser.stores[&chain.key].lock().unwrap().prepared().unwrap().is_none());
    assert_eq!(takeover_unit(&parser, BASELINE_PAYLOAD_TOPIC).await.unwrap().snapshot, first);

    *input.lock().unwrap() = next_snapshot;
    parser.reanchor_locked(&chain, false).await.unwrap();
    let next = parser.current(&chain.key).unwrap();
    assert_eq!(next.reference.journal_seq, before.journal_seq + 1);
    assert_eq!(next.reference.online_generation, before.generation + 1);
    assert_eq!(takeover_unit(&parser, BASELINE_PAYLOAD_TOPIC).await.unwrap().snapshot, next);
    println!("{}", json!({"scope":"LOCAL_CONTROLLED_BASELINE_PAYLOAD_CAPACITY", "max_bytes":limit,
        "unchanged_seq":after.journal_seq,"unchanged_generation":after.generation,
        "next_seq":next.reference.journal_seq,"next_generation":next.reference.online_generation}));
    drop(actor);
    parser.close().await;
    drop(parser);
    std::fs::remove_dir_all(seed_path).unwrap();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PG/Kafka via XONE_AUTHORITY_TEST_DSN_FILE and XONE_AUTHORITY_TEST_BROKER"]
async fn solana_old_generation_revocation_projects_and_recovers() {
    use xone_kafka_transport::{encode_unit, tail, KafkaProducer};

    let topic = OLD_GENERATION_REVOCATION_TOPIC;
    let (chain, _, rpc) = provider("old-generation-revocation", 0, 70).await;
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    configure_authority(&mut cfg, "revocation-recovery-owner".into(), &[(&chain, topic)]);
    cfg.config.journal.request_timeout_ms = 30_000;
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    let pg = parser.control.get().unwrap();
    let actor = parser.chain_actors[&chain.key].lock().await;
    let read_tail = || {
        let cfg = parser.config.clone();
        tokio::task::spawn_blocking(move || {
            tail(
                &cfg.config.journal.kafka.brokers,
                topic,
                cfg.config.journal.max_payload_bytes,
                128,
                Duration::from_secs(5),
            )
            .unwrap()
        })
    };

    for scenario in ["live", "prepared", "kafka-committed"] {
        let committed = parser.current(&chain.key).unwrap();
        let (intent, allocated) = {
            let mut writer = parser.writers[&chain.key].lock().await;
            let active = writer.as_mut().unwrap();
            let mut unpublished = committed.clone();
            unpublished.reference.canonical_epoch += 1;
            active.baseline(pg, &parser.config, &mut unpublished).await.unwrap();
            assert_eq!(unpublished.reference.journal_seq, committed.reference.journal_seq + 1);
            assert!(active.lease.generation > committed.reference.online_generation);
            assert!(active.lease.canonical_epoch > committed.reference.canonical_epoch);
            assert!(pg.check_owner_fence(&active.lease, &committed.reference, 0).await.is_err());
            (active.revocation(&committed).unwrap(), active.lease.clone())
        };
        let (before, before_cursor) = read_tail().await.unwrap();
        assert_eq!(before.unwrap().snapshot, committed);

        let existing_cursor = if scenario == "live" {
            parser.revoke_scope(&chain).await.unwrap();
            None
        } else {
            parser.stores[&chain.key].lock().unwrap().prepare(&intent).unwrap();
            assert!(parser.current(&chain.key).is_err());
            let already_committed = if scenario == "kafka-committed" {
                // Stop at the real Kafka/PG boundary with the prepared intent on disk.
                let cfg = parser.config.clone();
                let transaction_id = format!("xone.canonical.{}", chain.key);
                let unit = intent.clone();
                Some(tokio::task::spawn_blocking(move || {
                    let kafka = &cfg.config.journal.kafka;
                    let connection = kafka.connection(&cfg.root).unwrap();
                    let mut producer = KafkaProducer::open_with_connection(
                        &connection,
                        topic,
                        &transaction_id,
                        kafka.chunk_bytes,
                        cfg.config.journal.max_payload_bytes,
                        Duration::from_millis(kafka.transaction_timeout_ms),
                    )
                    .unwrap();
                    producer.observe_topic_id().unwrap();
                    producer.publish(&unit, || Ok(())).unwrap()
                }).await.unwrap())
            } else {
                None
            };
            parser.recover_revocation(&chain).await.unwrap();
            already_committed
        };

        let (tail, cursor) = read_tail().await.unwrap();
        assert_eq!(encode_unit(&tail.unwrap()).unwrap(), encode_unit(&intent).unwrap());
        assert!(cursor.offset > before_cursor.offset);
        if let Some(existing_cursor) = existing_cursor {
            assert_eq!(cursor, existing_cursor);
        }
        {
            let store = parser.stores[&chain.key].lock().unwrap();
            assert!(store.prepared().unwrap().is_none());
            assert_eq!(store.previous().unwrap(), intent.snapshot.reference);
        }
        assert_eq!(chain_status(&parser, &chain.key).await, StatusCode::SERVICE_UNAVAILABLE);
        {
            let writer = parser.writers[&chain.key].lock().await;
            let active = writer.as_ref().unwrap();
            let projection = pg.renew(&active.lease, 120_000).await.unwrap();
            assert_eq!(projection.journal_seq, intent.snapshot.reference.journal_seq);
            assert_eq!(projection.generation, allocated.generation);
            assert_eq!(projection.canonical_epoch, allocated.canonical_epoch);
            if scenario != "live" {
                assert!(projection.writer_epoch > allocated.writer_epoch);
            }
        }
        parser.commit_snapshot(&chain, committed, true, None).await.unwrap();
        let resumed = parser.current(&chain.key).unwrap().reference;
        assert_eq!(resumed.journal_seq, intent.snapshot.reference.journal_seq + 1);
        assert!(resumed.online_generation > allocated.generation);
        assert_eq!(resumed.canonical_epoch, allocated.canonical_epoch);
    }

    drop(actor);
    parser.close().await;
    rpc.abort();
    let _ = rpc.await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PG/Kafka via XONE_AUTHORITY_TEST_DSN_FILE and XONE_AUTHORITY_TEST_BROKER"]
async fn finalized_rpc_takeover_rejects_stale_and_conflicting_source_at_the_kafka_tip() {
    let unique = format!(
        "finalized-floor-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let (chain, source, server) = provider(&unique, 0, 70).await;
    let (mut cfg, old_path) = configuration(vec![chain.clone()]);
    configure_authority(
        &mut cfg,
        format!("{unique}-first"),
        &[(&chain, FINALIZED_TAKEOVER_TOPIC)],
    );
    cfg.config.journal.request_timeout_ms = 30_000;
    cfg.config.startup.max_baseline_age_ms = 120_000;
    source.slot.store(103, Ordering::Release);
    let owner = Parser::new(cfg.clone()).unwrap();
    owner.start().await.unwrap();
    let committed = owner.current(&chain.key).unwrap().reference;
    assert_eq!(committed.block.number_or_slot, 103);
    owner.close().await;
    let tip = finalized_takeover_tail(&owner).await;
    assert_eq!(tip.block, committed.block);
    drop(owner);

    let (_, new_path) = configuration(vec![chain.clone()]);
    cfg.config.state.path = new_path.to_string_lossy().into();
    cfg.config.control.instance_id = format!("{unique}-second");
    let successor = Parser::new(cfg).unwrap();
    source.slot.store(100, Ordering::Release);
    assert_eq!(
        successor.start().await.unwrap_err().0,
        "ACCOUNT_CONTEXT_BEFORE_FINALIZED"
    );
    assert_eq!(
        chain_status(&successor, &chain.key).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(successor.writers[&chain.key].lock().await.is_none());
    assert!(successor.stores[&chain.key]
        .lock()
        .unwrap()
        .previous()
        .is_none());
    assert_eq!(finalized_takeover_tail(&successor).await, tip);

    source.slot.store(103, Ordering::Release);
    source.fault.store(4, Ordering::Release);
    assert_eq!(
        successor.start().await.unwrap_err().0,
        "FINALIZED_BASELINE_CONFLICT"
    );
    assert!(successor.current(&chain.key).is_err());
    assert!(successor.writers[&chain.key].lock().await.is_none());
    assert_eq!(finalized_takeover_tail(&successor).await, tip);

    source.fault.store(0, Ordering::Release);
    successor.start().await.unwrap();
    let matching = successor.current(&chain.key).unwrap().reference;
    assert_eq!(matching.block, tip.block);
    assert!(matching.journal_seq > tip.journal_seq);
    assert!(matching.writer_epoch > tip.writer_epoch);

    source.slot.store(106, Ordering::Release);
    source.fault.store(4, Ordering::Release);
    assert_eq!(
        successor.reanchor(&chain, false).await.unwrap_err().0,
        "FINALIZED_BASELINE_ANCESTOR_CONFLICT"
    );
    assert_eq!(finalized_takeover_tail(&successor).await, matching);
    source.fault.store(0, Ordering::Release);
    successor.reanchor(&chain, false).await.unwrap();
    let recovered = successor.current(&chain.key).unwrap();
    assert_eq!(recovered.reference.block.number_or_slot, 106);
    let mut history_gaps = vec![Gap {
        from: 104,
        to: 105,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    }];
    assert_eq!(recovered.history_gaps, history_gaps);
    assert_eq!(
        finalized_takeover_tail(&successor).await,
        recovered.reference
    );

    source.slot.store(109, Ordering::Release);
    successor.reanchor(&chain, false).await.unwrap();
    history_gaps.push(Gap {
        from: 107,
        to: 108,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    });
    let refreshed = successor.current(&chain.key).unwrap();
    assert_eq!(refreshed.reference.block.number_or_slot, 109);
    assert_eq!(refreshed.history_gaps, history_gaps);
    assert_eq!(
        takeover_unit(&successor, FINALIZED_TAKEOVER_TOPIC)
            .await.unwrap().snapshot,
        refreshed
    );
    successor.close().await;

    let (_, cold_path) = configuration(vec![chain.clone()]);
    let mut cold_config = successor.config.as_ref().clone();
    cold_config.config.state.path = cold_path.to_string_lossy().into();
    cold_config.config.control.instance_id = format!("{unique}-cold");
    let cold = Parser::new(cold_config).unwrap();
    source.slot.store(112, Ordering::Release);
    cold.start().await.unwrap();
    history_gaps.push(Gap {
        from: 110,
        to: 111,
        reason: "HEAD_FIRST_HISTORY_DECOUPLED".into(),
    });
    let reopened = cold.current(&chain.key).unwrap();
    assert_eq!(reopened.reference.block.number_or_slot, 112);
    assert_eq!(reopened.history_gaps, history_gaps);
    assert_eq!(
        takeover_unit(&cold, FINALIZED_TAKEOVER_TOPIC)
            .await.unwrap().snapshot,
        reopened
    );
    println!("{}", json!({
        "scope": "LOCAL_CONTROLLED_FINALIZED_RPC_HISTORY_TAKEOVER",
        "refreshed_slot": refreshed.reference.block.number_or_slot,
        "refreshed_gaps": refreshed.history_gaps,
        "reopened_slot": reopened.reference.block.number_or_slot,
        "reopened_gaps": reopened.history_gaps,
    }));
    cold.close().await;
    let closed_tip = finalized_takeover_tail(&cold).await;
    assert!(closed_tip.journal_seq >= reopened.reference.journal_seq);
    assert!(takeover_tail(&successor, EMPTY_REPLACEMENT_TOPIC)
        .await
        .is_none());

    let (_, replacement_path) = configuration(vec![chain.clone()]);
    let mut wrong_topic = successor.config.as_ref().clone();
    wrong_topic.config.state.path = replacement_path.to_string_lossy().into();
    wrong_topic.config.control.instance_id = format!("{unique}-replacement");
    wrong_topic
        .config
        .journal
        .kafka
        .topics
        .insert(chain.key.clone(), EMPTY_REPLACEMENT_TOPIC.into());
    let replacement = Parser::new(wrong_topic).unwrap();
    assert_eq!(
        replacement.start().await.unwrap_err().0,
        "JOURNAL_COMMITTED_FLOOR_MISSING"
    );
    assert_eq!(
        chain_status(&replacement, &chain.key).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(replacement.writers[&chain.key].lock().await.is_none());
    {
        let store = replacement.stores[&chain.key].lock().unwrap();
        assert!(store.persisted_snapshot().unwrap().is_none());
        assert!(store.prepared().unwrap().is_none());
    }
    assert!(takeover_tail(&replacement, EMPTY_REPLACEMENT_TOPIC)
        .await
        .is_none());
    assert_eq!(finalized_takeover_tail(&replacement).await, closed_tip);

    replacement.close().await;
    server.abort();
    let _ = server.await;
    drop(replacement);
    drop(cold);
    drop(successor);
    std::fs::remove_dir_all(old_path).unwrap();
    std::fs::remove_dir_all(new_path).unwrap();
    std::fs::remove_dir_all(cold_path).unwrap();
    std::fs::remove_dir_all(replacement_path).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PG/Kafka via XONE_AUTHORITY_TEST_DSN_FILE and XONE_AUTHORITY_TEST_BROKER"]
async fn rust_post_open_store_failure_releases_lease_and_keeps_peer_ready() {
    let unique = format!(
        "post-open-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let (bad, _, bad_task) = provider(&format!("{unique}-a"), 0, 70).await;
    let (good, _, good_task) = provider(&format!("{unique}-b"), 0, 72).await;
    let (mut cfg, path) = configuration(vec![bad.clone(), good.clone()]);
    configure_authority(&mut cfg, unique, &[(&bad, BAD_TOPIC), (&good, GOOD_TOPIC)]);
    let parser = Parser::new(cfg).unwrap();
    let corrupt = b"invalid-json";
    parser.stores[&bad.key]
        .lock()
        .unwrap()
        .db
        .put(b"scope/ledger-v1", corrupt)
        .unwrap();

    // Keep cleanup outside the fallible body so a regression still closes the
    // real writers, joins the local RPC providers and removes the state tree.
    let started = std::time::Instant::now();
    let outcome = async {
        parser.start().await.map_err(|e| e.0)?;
        wait_until(|| parser.pending_start(&bad.key)).await;
        if parser.current(&bad.key).is_ok() {
            return Err("corrupt chain unexpectedly became ready".to_string());
        }
        if parser.writers[&bad.key].lock().await.is_some() {
            return Err("failed post-open writer was installed".to_string());
        }
        if parser
            .pending_starts
            .lock()
            .map_err(|_| "pending lock poisoned".to_string())?
            .get(&bad.key)
            .map(String::as_str)
            != Some("SCOPE_STORE_CORRUPT")
        {
            return Err("test did not reach the post-open ledger reconciliation gate".to_string());
        }
        if chain_status(&parser, &bad.key).await != StatusCode::SERVICE_UNAVAILABLE {
            return Err("corrupt chain HTTP did not reject the baseline".to_string());
        }
        let healthy = parser.current(&good.key).map_err(|e| e.0)?;
        if healthy.reference.block.chain_key != good.key
            || chain_status(&parser, &good.key).await != StatusCode::OK
        {
            return Err("post-open failure prevented the healthy peer baseline".to_string());
        }
        {
            let store = parser.stores[&bad.key]
                .lock()
                .map_err(|_| "state lock poisoned".to_string())?;
            if store.prepared().map_err(|e| e.0)?.is_some() {
                return Err("test did not isolate the scope-ledger recovery gate".to_string());
            }
            if store
                .db
                .get(b"scope/ledger-v1")
                .map_err(|e| e.to_string())?
                .as_deref()
                != Some(corrupt.as_slice())
            {
                return Err("failed recovery changed the corrupt evidence".to_string());
            }
        }
        let pg = parser
            .control
            .get()
            .ok_or_else(|| "missing authority connection".to_string())?;
        if started.elapsed() >= Duration::from_secs(30) {
            return Err("startup exceeded the unexpired-lease test window".to_string());
        }
        // This acquire happens long before the 120-second lease could expire.
        // The pre-fix implementation returns LEASE_NOT_OWNED here, even though
        // startup has already isolated the failed chain and reports B ready.
        let peer = tokio::time::timeout(
            Duration::from_secs(2),
            pg.acquire(
                &bad.key,
                &bad.owner_service,
                bad.assignment_version,
                "post-open-release-peer",
                120_000,
            ),
        )
        .await
        .map_err(|_| "peer acquire deadline".to_string())?
        .map_err(|e| format!("uninstalled writer leaked its acquired lease: {}", e.0))?;
        pg.release(&peer).await.map_err(|e| e.0)?;
        if parser.current(&good.key).map_err(|e| e.0)? != healthy {
            return Err("peer lease recovery changed the healthy generation".to_string());
        }
        Ok::<(), String>(())
    }
    .await;
    parser.close().await;
    bad_task.abort();
    good_task.abort();
    let _ = bad_task.await;
    let _ = good_task.await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
    outcome.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PG/Kafka via XONE_AUTHORITY_TEST_DSN_FILE and XONE_AUTHORITY_TEST_BROKER"]
async fn slow_peer_and_cancelled_tick_preserve_authority_and_kafka_commit() {
    let unique = format!("chain-worker-{}", std::process::id());
    let (a, slow, a_task) = provider(&format!("{unique}-a"), 3, 70).await;
    let (b, fast, b_task) = provider(&format!("{unique}-b"), 0, 72).await;
    let (mut cfg, path) = configuration(vec![a.clone(), b.clone()]);
    let topic = "test.rust-chain-actor-b";
    configure_authority(
        &mut cfg,
        unique.clone(),
        &[(&a, "test.rust-chain-actor-a"), (&b, topic)],
    );
    cfg.config.journal.request_timeout_ms = 30_000;
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    wait_until(|| slow.genesis_calls.load(Ordering::Acquire) == 1).await;
    let first = parser.current(&b.key).unwrap().reference;
    let deadline = || async {
        parser.writers[&b.key]
            .lock()
            .await
            .as_ref()
            .unwrap()
            .lease
            .expires_ms
    };
    let initial_expiry = deadline().await;
    tokio::time::timeout(Duration::from_secs(8), async {
        while deadline().await <= initial_expiry {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("idle peer lease did not renew");

    fast.slot.store(101, Ordering::Release);
    fast.fault.store(3, Ordering::Release);
    let caller = parser.clone();
    let waiter = tokio::spawn(async move { caller.tick().await });
    wait_until(|| fast.genesis_calls.load(Ordering::Acquire) == 2).await;
    waiter.abort();
    assert!(waiter.await.unwrap_err().is_cancelled());
    fast.resume.add_permits(1);
    wait_until(|| {
        parser
            .current(&b.key)
            .is_ok_and(|s| s.reference.block.number_or_slot == 101)
    })
    .await;
    let second = parser.current(&b.key).unwrap().reference;
    assert_eq!(second.block.parent_hash, first.block.hash);
    assert_eq!(second.writer_epoch, first.writer_epoch);
    assert_eq!(second.journal_seq, first.journal_seq + 1);
    assert!(second.online_generation > first.online_generation);

    tokio::time::timeout(Duration::from_secs(8), parser.close())
        .await
        .unwrap();
    slow.resume.add_permits(1);
    assert!(parser.stores[&a.key].lock().unwrap().previous().is_none());
    assert!(parser.writers[&b.key].lock().await.is_none());
    let pg = parser.control.get().unwrap();
    let peer = pg
        .acquire(
            &b.key,
            &b.owner_service,
            b.assignment_version,
            "released-peer",
            120_000,
        )
        .await
        .unwrap();
    assert!(peer.writer_epoch > first.writer_epoch);
    pg.release(&peer).await.unwrap();

    let brokers = parser.config.config.journal.kafka.brokers.clone();
    let journal_limit = parser.config.config.journal.max_payload_bytes;
    let records = tokio::task::spawn_blocking(move || {
        use xone_kafka_transport::{Cursor, Reader};
        let mut reader = Reader::open_unanchored(
            &brokers,
            &unique,
            &Cursor {
                topic: topic.into(),
                partition: 0,
                offset: 0,
            },
            journal_limit,
            128,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut records = Vec::new();
        let limit = std::time::Instant::now() + Duration::from_secs(5);
        while records.len() < 3 && std::time::Instant::now() < limit {
            if let Some(unit) = reader.poll(Duration::from_millis(50)).unwrap() {
                records.push((unit.kind, unit.snapshot.reference));
            }
        }
        records
    })
    .await
    .unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0], ("ONLINE_BASELINE_COMMIT".into(), first));
    assert_eq!(
        records[1],
        ("ONLINE_BASELINE_COMMIT".into(), second.clone())
    );
    assert_eq!(records[2].0, "ONLINE_SCOPE_REVOKED");
    assert_eq!(records[2].1.block, second.block);
    assert_eq!(records[2].1.journal_seq, second.journal_seq + 1);
    a_task.abort();
    b_task.abort();
    let _ = a_task.await;
    let _ = b_task.await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}
