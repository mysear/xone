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
const COMMITTED_HISTORY_GAPS_TOPIC: &str = "test.rust-committed-history-gaps";
const BASELINE_PAYLOAD_TOPIC: &str = "test.rust-baseline-payload-capacity";
const EXPIRED_FLOOR_TOPIC: &str = "test.rust-expired-committed-floor";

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
#[ignore = "requires isolated PostgreSQL and Kafka with test.rust-final-gate-fence"]
async fn final_gate_lease_loss_prevents_visible_kafka_commit() {
    const TOPIC: &str = "test.rust-final-gate-fence";
    let unique = format!("final-gate-{}", std::process::id());
    let (chain, source, rpc) = provider(&unique, 0, 70).await;
    let (mut cfg, old_path) = configuration(vec![chain.clone()]);
    configure_authority(&mut cfg, format!("{unique}-first"), &[(&chain, TOPIC)]);
    cfg.config.journal.request_timeout_ms = 30_000;
    cfg.config.startup.max_baseline_age_ms = 120_000;
    source.slot.store(103, Ordering::Release);
    let owner = Parser::new(cfg.clone()).unwrap();
    owner.start().await.unwrap();
    let mut next = owner.current(&chain.key).unwrap();
    let committed = next.reference.clone();
    assert_eq!(takeover_tail(&owner, TOPIC).await, Some(committed.clone()));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let result = {
        let _actor = owner.chain_actors[&chain.key].lock().await;
        let mut writers = owner.writers[&chain.key].lock().await;
        let writer = writers.as_mut().unwrap();
        let pg = owner.control.get().unwrap();
        writer.baseline(pg, &owner.config, &mut next).await.unwrap();
        let unit = Unit {
            kind: "ONLINE_BASELINE_COMMIT".into(),
            snapshot: next,
            normalized_facts: None,
        };
        owner.stores[&chain.key].lock().unwrap().prepare(&unit).unwrap();
        let control = pg.clone();
        let lease = writer.lease.clone();
        let seen = calls.clone();
        let runtime = tokio::runtime::Handle::current();
        writer.publish_guarded(
            pg, &owner.config, unit,
            move |_| {
                // The second gate runs after delivery and before EndTxn.
                if seen.fetch_add(1, Ordering::SeqCst) == 1 {
                    runtime.block_on(control.release(&lease))?;
                }
                Ok(())
            },
            |_| Ok(()),
        ).await
    };
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    owner.close().await;
    drop(owner);

    // Reopen the transactional producer to resolve the abandoned transaction.
    // A stale source prevents the successor from writing a new baseline yet.
    let (_, new_path) = configuration(vec![chain.clone()]);
    cfg.config.state.path = new_path.to_string_lossy().into();
    cfg.config.control.instance_id = format!("{unique}-second");
    let successor = Parser::new(cfg).unwrap();
    source.slot.store(100, Ordering::Release);
    assert_eq!(successor.start().await.unwrap_err().0, "ACCOUNT_CONTEXT_BEFORE_FINALIZED");
    let reopened = takeover_tail(&successor, TOPIC).await.unwrap();
    assert_eq!(reopened, committed, "lost lease advanced the committed Kafka tail");
    assert_eq!(result.unwrap_err().0, "CONTROL_SCOPE_FENCE_CHANGED");
    source.slot.store(106, Ordering::Release);
    successor.start().await.unwrap();
    let continued = successor.current(&chain.key).unwrap().reference;
    assert!(continued.writer_epoch > committed.writer_epoch);
    assert!(continued.journal_seq > committed.journal_seq);
    assert_eq!(continued.block.number_or_slot, 106);
    assert_eq!(takeover_tail(&successor, TOPIC).await, Some(continued.clone()));
    successor.close().await;
    drop(successor);
    rpc.abort();
    std::fs::remove_dir_all(old_path).unwrap();
    std::fs::remove_dir_all(new_path).unwrap();
    println!("{}", serde_json::json!({
        "scope": "LOCAL_CONTROLLED_FINAL_GATE_LEASE_LOSS",
        "topic": TOPIC,
        "before_seq": committed.journal_seq,
        "reopened_seq": reopened.journal_seq,
        "continued_seq": continued.journal_seq,
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Kafka with test.rust-expired-committed-floor"]
async fn finalized_rpc_cold_fully_expired_journal_recovers_exact_floor() {
    use rdkafka::{admin::{AdminClient, AdminOptions}, client::DefaultClientContext, Offset, TopicPartitionList};
    use xone_kafka_transport::{consumer_topic_id, owner_replay_tail_with_topic_id};

    let unique = format!("expired-floor-{}", std::process::id());
    let (chain, source, rpc) = provider(&unique, 0, 70).await;
    let (mut config, owner_path) = configuration(vec![chain.clone()]);
    configure_authority(&mut config, unique.clone(), &[(&chain, EXPIRED_FLOOR_TOPIC)]);
    config.config.journal.request_timeout_ms = 30_000;
    config.config.startup.max_baseline_age_ms = 120_000;
    let connection = config.config.journal.kafka.connection(&config.root).unwrap();
    let max_payload = config.config.journal.max_payload_bytes;
    let timeout = Duration::from_secs(8);
    let owner = Parser::new(config.clone()).unwrap();
    source.slot.store(103, Ordering::Release);
    owner.start().await.unwrap();
    source.slot.store(106, Ordering::Release);
    owner.reanchor(&chain, false).await.unwrap();
    let previously_served = owner.current(&chain.key).unwrap();
    assert_eq!(previously_served.reference.block.number_or_slot, 106);
    assert_eq!(previously_served.history_gaps, vec![Gap {
        from: 104, to: 105, reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    }]);
    owner.close().await;
    drop(owner);

    let physical = config.config.journal.kafka.connection(&config.root).unwrap();
    let (topic_id, revoked) = tokio::task::spawn_blocking(move || {
        let id = consumer_topic_id(&physical, EXPIRED_FLOOR_TOPIC, timeout).unwrap().unwrap();
        let replay = owner_replay_tail_with_topic_id(
            &physical, EXPIRED_FLOOR_TOPIC, max_payload, 128, timeout, None, Some(&id),
        ).unwrap();
        (id, replay.latest.unwrap())
    }).await.unwrap();
    assert_eq!(revoked.unit.kind, "ONLINE_SCOPE_REVOKED");
    assert_eq!(revoked.unit.snapshot.reference.block, previously_served.reference.block);
    assert_eq!(revoked.unit.snapshot.reference.journal_seq, previously_served.reference.journal_seq + 1);
    assert_eq!(revoked.unit.snapshot.history_gaps, previously_served.history_gaps);

    let admin: AdminClient<DefaultClientContext> = rdkafka::ClientConfig::new()
        .set("bootstrap.servers", config.config.journal.kafka.brokers.join(","))
        .create().unwrap();
    let mut prune = TopicPartitionList::new();
    let boundary = revoked.cursor.offset.checked_add(1).unwrap();
    prune.add_partition_offset(EXPIRED_FLOOR_TOPIC, 0, Offset::Offset(boundary)).unwrap();
    let clipped = admin.delete_records(
        &prune, &AdminOptions::new().request_timeout(Some(timeout)).operation_timeout(Some(timeout)),
    ).await.unwrap();
    let partition = clipped.find_partition(EXPIRED_FLOOR_TOPIC, 0).unwrap();
    partition.error().unwrap();
    assert_eq!(partition.offset(), Offset::Offset(boundary));

    let (_, new_path) = configuration(vec![chain.clone()]);
    config.config.state.path = new_path.to_string_lossy().into();
    config.config.control.instance_id = format!("{unique}-successor");
    let cold = Parser::new(config).unwrap();
    assert!(cold.stores[&chain.key].lock().unwrap().persisted_snapshot().unwrap().is_none());
    assert!(cold.stores[&chain.key].lock().unwrap().prepared().unwrap().is_none());
    source.slot.store(109, Ordering::Release);
    cold.start().await.unwrap();
    let resumed = cold.current(&chain.key).unwrap();
    let mut expected_gaps = previously_served.history_gaps;
    expected_gaps.push(Gap { from: 107, to: 108, reason: "HEAD_FIRST_HISTORY_DECOUPLED".into() });
    assert_eq!(resumed.reference.block.number_or_slot, 109);
    assert_eq!(resumed.reference.journal_seq, revoked.unit.snapshot.reference.journal_seq + 1);
    assert!(resumed.reference.writer_epoch > revoked.unit.snapshot.reference.writer_epoch);
    assert_eq!(resumed.history_gaps, expected_gaps);
    assert_eq!(chain_status(&cold, &chain.key).await, StatusCode::OK);
    let pinned_topic = topic_id.clone();
    let latest = tokio::task::spawn_blocking(move || owner_replay_tail_with_topic_id(
        &connection, EXPIRED_FLOOR_TOPIC, max_payload, 128, timeout, None, Some(&pinned_topic),
    ).unwrap().latest.unwrap()).await.unwrap();
    assert_eq!(latest.unit.snapshot, resumed);
    assert_eq!(latest.position.unwrap().begin_offset, boundary);
    println!("{}", json!({"topic_id": topic_id, "expired_through": boundary,
        "previous": revoked.unit.snapshot.reference, "resumed": resumed.reference,
        "history_gaps": resumed.history_gaps}));
    cold.close().await;
    rpc.abort();
    let _ = rpc.await;
    drop(cold);
    std::fs::remove_dir_all(owner_path).unwrap();
    std::fs::remove_dir_all(new_path).unwrap();
}

async fn history_gap_server(parser: &Parser, chain: &str) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = parser.handler();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        format!("http://{address}/internal/chains/{chain}/history-gaps"),
        server,
    )
}

async fn history_gap_page(client: &reqwest::Client, url: &str, query: &str) -> Value {
    client
        .get(format!("{url}?{query}"))
        .bearer_auth("local-history-gap-fixture")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn wait_for_indexed_gap_page(client: &reqwest::Client, url: &str, limit: u64, ordinal: u64) -> Value {
    let query = format!("limit={limit}");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let page = history_gap_page(client, url, &query).await;
            if page["pin"]["ordinal"] == ordinal && page["pending"] == false {
                return page;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("committed history gap declarations were not indexed")
}

async fn assert_pending_gap_prefix(client: &reqwest::Client, url: &str, pin_query: &str) {
    let pending = history_gap_page(client, url, "limit=6").await;
    assert_eq!(pending["pending"], true);
    assert!(pending["pin"].is_null());
    assert!(pending["next_after"].is_null());
    assert_eq!(pending["records"], json!([]));
    let response = client
        .get(format!("{url}?{pin_query}"))
        .bearer_auth("local-history-gap-fixture")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["error"], "HISTORY_GAP_LEDGER_PREFIX_PENDING");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Kafka with test.rust-committed-history-gaps"]
async fn finalized_rpc_committed_history_gap_pages_survive_restart() {
    use xone_kafka_transport::{
        consumer_checkpoint_at_with_expected_topic_id, consumer_topic_id, encode_unit, Cursor,
    };

    let unique = format!("history-gap-pages-{}", std::process::id());
    let (chain, source, rpc) = provider(&unique, 0, 70).await;
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    configure_authority(&mut cfg, unique, &[(&chain, COMMITTED_HISTORY_GAPS_TOPIC)]);
    cfg.token = "local-history-gap-fixture".into();
    cfg.config.journal.request_timeout_ms = 30_000;
    cfg.config.startup.max_baseline_age_ms = 120_000;
    source.slot.store(103, Ordering::Release);
    let parser = Parser::new(cfg.clone()).unwrap();
    parser.start().await.unwrap();
    assert!(parser.current(&chain.key).unwrap().history_gaps.is_empty());
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .unwrap();
    let public = client.get(format!("{url}?limit=1")).send().await.unwrap();
    assert_eq!(public.status(), StatusCode::UNAUTHORIZED);

    let mut committed = Vec::new();
    for slot in [106, 109] {
        source.slot.store(slot, Ordering::Release);
        parser.reanchor(&chain, false).await.unwrap();
        committed.push(parser.current(&chain.key).unwrap());
    }
    let first = wait_for_indexed_gap_page(&client, &url, 1, 2).await;
    let pin = first["pin"].clone();
    assert_eq!(pin["ordinal"], 2);
    assert_eq!(first["records"].as_array().unwrap().len(), 1);
    assert_eq!(first["next_after"], 1);
    let pin_sha = pin["sha256"].as_str().unwrap();
    let first_query = format!("limit=1&through=2&sha256={pin_sha}");
    let next_query = format!("limit=1&after=1&through=2&sha256={pin_sha}");
    let unpinned = client
        .get(format!("{url}?limit=1&after=1"))
        .bearer_auth("local-history-gap-fixture")
        .send()
        .await
        .unwrap();
    assert_eq!(unpinned.status(), StatusCode::BAD_REQUEST);

    source.slot.store(112, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    committed.push(parser.current(&chain.key).unwrap());
    let latest = wait_for_indexed_gap_page(&client, &url, 3, 3).await;
    let second = history_gap_page(&client, &url, &next_query).await;
    assert_eq!(second["pin"], pin);
    assert_eq!(second["records"].as_array().unwrap().len(), 1);
    assert!(second["next_after"].is_null());
    assert_eq!(latest["pin"]["ordinal"], 3);
    assert!(latest["next_after"].is_null());
    let records = latest["records"].as_array().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(first["records"][0], records[0]);
    assert_eq!(second["records"][0], records[1]);

    let mut checks = Vec::new();
    for (index, (entry, snapshot)) in records.iter().zip(&committed).enumerate() {
        let ordinal = index as u64 + 1;
        let slot = snapshot.reference.block.number_or_slot;
        let expected = Gap {
            from: slot - 2,
            to: slot - 1,
            reason: "FINALIZED_RPC_HISTORY_GAP".into(),
        };
        assert_eq!(entry["ordinal"], ordinal);
        assert_eq!(entry["gap"], json!(expected));
        assert_eq!(snapshot.history_gaps.len(), index + 1);
        assert_eq!(snapshot.history_gaps.last(), Some(&expected));
        assert_eq!(entry["reference"], json!(snapshot.reference));
        let cursor: Cursor = serde_json::from_value(entry["cursor"].clone()).unwrap();
        assert_eq!(cursor.topic, COMMITTED_HISTORY_GAPS_TOPIC);
        assert_eq!(cursor.partition, 0);
        if index == 0 {
            assert!(entry["previous"].is_null());
        } else {
            assert_eq!(
                entry["previous"],
                json!({
                    "ordinal": ordinal - 1,
                    "sha256": records[index - 1]["sha256"],
                })
            );
        }
        checks.push((cursor, (*snapshot).clone()));
    }
    assert_eq!(pin["sha256"], records[1]["sha256"]);
    assert_eq!(latest["pin"]["sha256"], records[2]["sha256"]);
    assert!(checks
        .windows(2)
        .all(|pair| pair[0].0.offset < pair[1].0.offset));

    let kafka = cfg.config.journal.kafka.clone();
    let config_root = cfg.root.clone();
    let maximum = cfg.config.journal.max_payload_bytes;
    let verify_original_units = |checks: Vec<(Cursor, Snapshot)>| {
        let connection = kafka.connection(&config_root).unwrap();
        tokio::task::spawn_blocking(move || {
            let timeout = Duration::from_secs(6);
            let topic_id = consumer_topic_id(&connection, COMMITTED_HISTORY_GAPS_TOPIC, timeout)
                .unwrap()
                .expect("native Kafka Topic UUID");
            for (cursor, snapshot) in checks {
                let unit = consumer_checkpoint_at_with_expected_topic_id(
                    &connection,
                    &cursor,
                    maximum,
                    128,
                    timeout,
                    &topic_id,
                )
                .unwrap();
                assert_eq!(unit.kind, "ONLINE_BASELINE_COMMIT");
                assert_eq!(unit.snapshot, snapshot);
            }
            topic_id
        })
    };
    let topic_id = verify_original_units(checks.clone()).await.unwrap();

    let actor = parser.chain_actors[&chain.key].lock().await;
    let last = committed.last().unwrap();
    let tail = takeover_unit(&parser, COMMITTED_HISTORY_GAPS_TOPIC)
        .await
        .unwrap();
    assert_eq!(&tail.snapshot, last);
    let mut candidate = (*last).clone();
    candidate.reference.online_generation += 1;
    candidate.reference.journal_seq += 1;
    candidate.reference.block.number_or_slot = 115;
    candidate.reference.block.parent_hash = later_block_hash(114);
    candidate.reference.block.hash = later_block_hash(115);
    for pool in &mut candidate.pools {
        if let Some(orca) = &mut pool.orca_whirlpool {
            orca.bank_slot = 115;
        }
    }
    candidate.history_gaps.push(Gap {
        from: 113,
        to: 114,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    });
    let intent = Unit {
        kind: "ONLINE_BASELINE_COMMIT".into(),
        snapshot: candidate,
        normalized_facts: None,
    };
    parser.stores[&chain.key]
        .lock()
        .unwrap()
        .prepare(&intent)
        .unwrap();
    assert_eq!(history_gap_page(&client, &url, "limit=3").await, latest);
    let impossible = client
        .get(format!(
            "{url}?limit=1&after=3&through=4&sha256={}",
            latest["pin"]["sha256"].as_str().unwrap()
        ))
        .bearer_auth("local-history-gap-fixture")
        .send()
        .await
        .unwrap();
    assert_eq!(impossible.status(), StatusCode::CONFLICT);
    let observed_tail = takeover_unit(&parser, COMMITTED_HISTORY_GAPS_TOPIC)
        .await
        .unwrap();
    assert_eq!(
        encode_unit(&observed_tail).unwrap(),
        encode_unit(&tail).unwrap()
    );
    parser.stores[&chain.key]
        .lock()
        .unwrap()
        .discard_prepared()
        .unwrap();
    drop(actor);
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);

    let parser = Parser::new(cfg.clone()).unwrap();
    parser.start().await.unwrap();
    assert_eq!(
        parser.current(&chain.key).unwrap().history_gaps,
        last.history_gaps
    );
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    assert_eq!(history_gap_page(&client, &url, &first_query).await, first);
    assert_eq!(history_gap_page(&client, &url, &next_query).await, second);
    assert_eq!(history_gap_page(&client, &url, "limit=3").await, latest);

    let sha256 = latest["pin"]["sha256"].as_str().unwrap();
    let archive_query = format!("limit=2&through=3&sha256={sha256}");
    let archive_tail_query = format!("{archive_query}&after=2");
    let archive_first = history_gap_page(&client, &url, &archive_query).await;
    let archive_tail = history_gap_page(&client, &url, &archive_tail_query).await;
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);

    let archive = path.join("gap-archive");
    std::fs::create_dir(&archive).unwrap();
    let early_file = archive.join("page-00000000000000000002.json");
    let tail_file = archive.join("page-00000000000000000003.json");
    std::fs::write(&tail_file, serde_json::to_vec(&archive_tail).unwrap()).unwrap();
    let seal = || crate::service::seal_history_gap_archive(&cfg, &chain.key, &archive, 3, sha256);
    assert_eq!(seal().unwrap_err().0, "HISTORY_GAP_ARCHIVE_PAGE_MISSING");

    let parser = Parser::new(cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let unsealed = parser.current(&chain.key).unwrap();
    assert!(unsealed.history_gap_archive.is_none());
    assert_eq!(unsealed.history_gaps, last.history_gaps);
    assert_eq!(
        takeover_unit(&parser, COMMITTED_HISTORY_GAPS_TOPIC)
            .await
            .unwrap()
            .snapshot,
        unsealed,
    );
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    source.slot.store(115, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    let fourth = Gap {
        from: 113,
        to: 114,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    };
    let unsealed = parser.current(&chain.key).unwrap();
    assert_eq!(unsealed.history_gaps.len(), 4);
    assert_eq!(unsealed.history_gaps.last(), Some(&fourth));
    assert!(unsealed.history_gap_archive.is_none());
    let original_extended = wait_for_indexed_gap_page(&client, &url, 4, 4).await;
    assert_eq!(original_extended["records"][3]["previous"], latest["pin"]);
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);

    std::fs::write(&early_file, serde_json::to_vec(&archive_first).unwrap()).unwrap();
    seal().unwrap();
    let archive_pin = xone_domain::HistoryGapArchiveRef {
        through: 3,
        sha256: sha256.into(),
    };
    let parser = Parser::new(cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let sealed = parser.current(&chain.key).unwrap();
    assert_eq!(sealed.reference.block, unsealed.reference.block);
    assert!(sealed.reference.journal_seq > unsealed.reference.journal_seq);
    assert_eq!(sealed.history_gap_archive.as_ref(), Some(&archive_pin));
    assert_eq!(
        sealed.history_gaps.as_slice(),
        std::slice::from_ref(&fourth)
    );
    let sealed_unit = takeover_unit(&parser, COMMITTED_HISTORY_GAPS_TOPIC)
        .await
        .unwrap();
    assert_eq!(sealed_unit.kind, "ONLINE_BASELINE_COMMIT");
    assert_eq!(sealed_unit.snapshot, sealed);
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    assert_eq!(
        history_gap_page(&client, &url, &archive_query).await,
        archive_first
    );
    assert_eq!(
        history_gap_page(&client, &url, &archive_tail_query).await,
        archive_tail
    );
    assert_eq!(
        wait_for_indexed_gap_page(&client, &url, 4, 4).await,
        original_extended
    );
    assert_eq!(verify_original_units(checks).await.unwrap(), topic_id);
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);

    std::fs::remove_file(&early_file).unwrap();
    cfg.config.state.path = path.join("restored-owner").to_str().unwrap().into();
    let restore = || restore_history_gap_archive(&cfg, &chain.key, &archive, 3, sha256);
    assert_eq!(restore().unwrap_err().0, "HISTORY_GAP_ARCHIVE_PAGE_MISSING");

    let partial = Parser::new(cfg.clone()).unwrap();
    let (url, http) = history_gap_server(&partial, &chain.key).await;
    let pending = history_gap_page(&client, &url, "limit=3").await;
    assert!(pending["pin"].is_null());
    assert_eq!(pending["records"], json!([]));
    assert_eq!(
        partial.start().await.unwrap_err().0,
        "HISTORY_GAP_LEDGER_IMPORT_PENDING"
    );
    partial.close().await;
    http.abort();
    let _ = http.await;
    drop(partial);

    let mut altered = archive_first.clone();
    altered["records"][0]["gap"]["to"] = json!(104);
    std::fs::write(&early_file, serde_json::to_vec(&altered).unwrap()).unwrap();
    assert_eq!(
        restore().unwrap_err().0,
        "HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"
    );
    std::fs::write(&early_file, serde_json::to_vec(&archive_first).unwrap()).unwrap();
    restore().unwrap();
    restore().unwrap();

    let parser = Parser::new(cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let restored = parser.current(&chain.key).unwrap();
    assert_eq!(restored.reference.block, sealed.reference.block);
    assert_eq!(restored.history_gap_archive.as_ref(), Some(&archive_pin));
    assert_eq!(
        restored.history_gaps.as_slice(),
        std::slice::from_ref(&fourth)
    );
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    let restored_page = wait_for_indexed_gap_page(&client, &url, 4, 4).await;
    assert_eq!(restored_page["records"][3]["gap"], json!(fourth));
    assert_eq!(restored_page["records"][3]["previous"], latest["pin"]);
    assert_eq!(
        history_gap_page(&client, &url, &archive_query).await,
        archive_first
    );
    assert_eq!(
        history_gap_page(&client, &url, &archive_tail_query).await,
        archive_tail
    );

    source.slot.store(118, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    let fifth = Gap {
        from: 116,
        to: 117,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    };
    let continued = parser.current(&chain.key).unwrap();
    assert_eq!(continued.reference.block.number_or_slot, 118);
    assert_eq!(continued.history_gap_archive.as_ref(), Some(&archive_pin));
    assert_eq!(continued.history_gaps, vec![fourth, fifth.clone()]);
    assert_eq!(
        takeover_unit(&parser, COMMITTED_HISTORY_GAPS_TOPIC)
            .await
            .unwrap()
            .snapshot,
        continued,
    );
    let extended = wait_for_indexed_gap_page(&client, &url, 5, 5).await;
    assert_eq!(extended["records"][4]["previous"], restored_page["pin"]);
    assert_eq!(extended["records"][4]["gap"], json!(fifth));
    assert_eq!(
        history_gap_page(&client, &url, &archive_tail_query).await,
        archive_tail
    );
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);

    // This successor has the compact Kafka watermark and has never imported its archive.
    let delayed_path = path.join("pending-cold-owner");
    assert!(!delayed_path.exists());
    cfg.config.state.path = delayed_path.to_str().unwrap().into();
    let parser = Parser::new(cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let delayed_first = parser.current(&chain.key).unwrap();
    assert_eq!(delayed_first.reference.block, continued.reference.block);
    assert_eq!(
        delayed_first.history_gap_archive.as_ref(),
        Some(&archive_pin)
    );
    assert_eq!(delayed_first.history_gaps, continued.history_gaps);
    let delayed_first_cursor = parser.stores[&chain.key]
        .lock()
        .unwrap()
        .bootstrap_head()
        .unwrap()
        .1;
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    assert_pending_gap_prefix(&client, &url, &archive_query).await;

    source.slot.store(121, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    let sixth = Gap {
        from: 119,
        to: 120,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    };
    let mut pending_inline = delayed_first.history_gaps.clone();
    pending_inline.push(sixth.clone());
    let delayed_next = parser.current(&chain.key).unwrap();
    assert_eq!(delayed_next.reference.block.number_or_slot, 121);
    assert_eq!(
        delayed_next.history_gap_archive.as_ref(),
        Some(&archive_pin)
    );
    assert_eq!(delayed_next.history_gaps, pending_inline);
    let delayed_next_cursor = parser.stores[&chain.key]
        .lock()
        .unwrap()
        .bootstrap_head()
        .unwrap()
        .1;
    assert!(delayed_next_cursor.offset > delayed_first_cursor.offset);
    assert_eq!(
        verify_original_units(vec![
            (delayed_first_cursor.clone(), delayed_first.clone()),
            (delayed_next_cursor.clone(), delayed_next.clone()),
        ])
        .await
        .unwrap(),
        topic_id,
    );
    assert_pending_gap_prefix(&client, &url, &archive_query).await;
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);

    let parser = Parser::new(cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let delayed_reopened = parser.current(&chain.key).unwrap();
    assert_eq!(
        delayed_reopened.reference.block,
        delayed_next.reference.block
    );
    assert!(delayed_reopened.reference.journal_seq > delayed_next.reference.journal_seq);
    assert_eq!(
        delayed_reopened.history_gap_archive.as_ref(),
        Some(&archive_pin)
    );
    assert_eq!(delayed_reopened.history_gaps, pending_inline);
    assert_eq!(
        takeover_unit(&parser, COMMITTED_HISTORY_GAPS_TOPIC)
            .await
            .unwrap()
            .snapshot,
        delayed_reopened,
    );
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    assert_pending_gap_prefix(&client, &url, &archive_query).await;
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);

    let restore_delayed = || restore_history_gap_archive(&cfg, &chain.key, &archive, 3, sha256);
    std::fs::remove_file(&early_file).unwrap();
    for (page, error) in [
        (None, "HISTORY_GAP_ARCHIVE_PAGE_MISSING"),
        (Some(&altered), "HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"),
    ] {
        if let Some(page) = page {
            std::fs::write(&early_file, serde_json::to_vec(page).unwrap()).unwrap();
        }
        assert_eq!(restore_delayed().unwrap_err().0, error);
        let parser = Parser::new(cfg.clone()).unwrap();
        let (url, http) = history_gap_server(&parser, &chain.key).await;
        assert_pending_gap_prefix(&client, &url, &archive_query).await;
        parser.close().await;
        http.abort();
        let _ = http.await;
        drop(parser);
    }

    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    let current = parser.current(&chain.key).unwrap();
    assert_eq!(current.reference.block, delayed_next.reference.block);
    assert_eq!(current.history_gap_archive.as_ref(), Some(&archive_pin));
    assert_eq!(current.history_gaps, pending_inline);
    let (url, http) = history_gap_server(&parser, &chain.key).await;
    assert_pending_gap_prefix(&client, &url, &archive_query).await;
    let status_url = format!("{}/status", url.strip_suffix("/history-gaps").unwrap());
    let status = || async {
        client
            .get(&status_url)
            .bearer_auth("local-history-gap-fixture")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let post = |page: &Value| {
        client
            .post(&url)
            .bearer_auth("local-history-gap-fixture")
            .json(page)
            .send()
    };

    let response = client.post(&url).json(&archive_first).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_pending_gap_prefix(&client, &url, &archive_query).await;
    let tail_progress: Value = post(&archive_tail)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tail_progress["pin"], latest["pin"]);
    assert_eq!(
        tail_progress["next_through"],
        archive_tail["records"][0]["previous"]
    );
    assert_pending_gap_prefix(&client, &url, &archive_query).await;

    let response = post(&altered).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID");
    let mut wrong_pin = archive_tail.clone();
    wrong_pin["pin"]["sha256"] = json!("0".repeat(64));
    let response = post(&wrong_pin).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "HISTORY_GAP_LEDGER_IMPORT_CONFLICT");
    assert_pending_gap_prefix(&client, &url, &archive_query).await;
    assert_eq!(status().await["snapshot_ref"], json!(current.reference));

    let complete: Value = post(&archive_first)
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(complete["pin"], latest["pin"]);
    assert!(complete["next_through"].is_null());
    let repaired = wait_for_indexed_gap_page(&client, &url, 6, 6).await;
    assert_eq!(
        history_gap_page(&client, &url, &archive_query).await,
        archive_first
    );
    assert_eq!(
        history_gap_page(&client, &url, &archive_tail_query).await,
        archive_tail
    );
    let repaired_records = repaired["records"].as_array().unwrap();
    assert_eq!(repaired_records.len(), 6);
    assert_eq!(&repaired_records[..3], records.as_slice());
    for (index, (gap, snapshot, cursor)) in [
        (&pending_inline[0], &delayed_first, &delayed_first_cursor),
        (&pending_inline[1], &delayed_first, &delayed_first_cursor),
        (&sixth, &delayed_next, &delayed_next_cursor),
    ]
    .into_iter()
    .enumerate()
    {
        let ordinal = 4 + index;
        let record = &repaired_records[ordinal - 1];
        assert_eq!(record["ordinal"], ordinal);
        assert_eq!(record["gap"], json!(gap));
        assert_eq!(record["reference"], json!(snapshot.reference));
        assert_eq!(record["cursor"], json!(cursor));
        assert_eq!(
            record["previous"],
            json!({
                "ordinal": ordinal - 1, "sha256": repaired_records[ordinal - 2]["sha256"],
            })
        );
    }
    assert!(repaired["next_after"].is_null());
    for page in [&archive_first, &archive_tail] {
        let retried: Value = post(page)
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(retried, complete);
    }
    assert_eq!(history_gap_page(&client, &url, "limit=6").await, repaired);
    assert_eq!(status().await["snapshot_ref"], json!(current.reference));

    source.slot.store(124, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    let seventh = Gap {
        from: 122,
        to: 123,
        reason: "FINALIZED_RPC_HISTORY_GAP".into(),
    };
    let published = parser.current(&chain.key).unwrap();
    assert_eq!(
        published.reference.writer_epoch,
        current.reference.writer_epoch
    );
    assert_eq!(
        published.reference.journal_seq,
        current.reference.journal_seq + 1
    );
    assert_eq!(published.reference.block.number_or_slot, 124);
    assert_eq!(published.history_gap_archive.as_ref(), Some(&archive_pin));
    pending_inline.push(seventh.clone());
    assert_eq!(published.history_gaps, pending_inline);
    let published_cursor = parser.stores[&chain.key]
        .lock()
        .unwrap()
        .bootstrap_head()
        .unwrap()
        .1;
    assert_eq!(
        verify_original_units(vec![(published_cursor.clone(), published.clone())])
            .await
            .unwrap(),
        topic_id,
    );
    let after_post = wait_for_indexed_gap_page(&client, &url, 7, 7).await;
    let last_record = &after_post["records"][6];
    assert_eq!(last_record["ordinal"], 7);
    assert_eq!(last_record["gap"], json!(seventh));
    assert_eq!(last_record["reference"], json!(published.reference));
    assert_eq!(last_record["cursor"], json!(published_cursor));
    assert_eq!(last_record["previous"], repaired["pin"]);
    assert_eq!(status().await["snapshot_ref"], json!(published.reference));
    assert_eq!(
        history_gap_page(&client, &url, &archive_query).await,
        archive_first
    );
    assert_eq!(
        history_gap_page(&client, &url, &archive_tail_query).await,
        archive_tail
    );

    println!(
        "{}",
        json!({
            "scope": "LOCAL_CONTROLLED_COMMITTED_SOLANA_HISTORY_GAP_LEDGER",
            "topic_id": topic_id, "older_pin": pin, "latest_page": latest,
            "prepared_only_excluded": true, "same_disk_reopen_verified": true,
            "partial_archive_hidden": true, "altered_page_rejected": true,
            "cold_owner_recovered_exact_pin": true, "next_gap_extends_restored_pin": true,
            "incomplete_seal_kept_inline_gaps": true, "sealed_archive": archive_pin,
            "sealed_reference": sealed.reference, "sealed_inline_gaps": sealed.history_gaps,
            "cold_continued_reference": continued.reference,
            "cold_continued_inline_gaps": continued.history_gaps,
            "extended_pin": extended["pin"],
            "unavailable_archive_kept_owner_ready": true,
            "unavailable_archive_pending_survived_reopen": true,
            "pending_archival_inputs_replayed_once": true,
            "pending_recovery_reference": delayed_reopened.reference,
            "repaired_archive_tail": repaired["pin"],
            "online_archive_restored_without_revocation": true,
            "online_page_retry_verified": true,
            "online_repair_reference": current.reference,
            "continued_after_online_repair": published.reference,
            "continued_archive_tail": after_post["pin"],
        })
    );
    parser.close().await;
    http.abort();
    let _ = http.await;
    rpc.abort();
    let _ = rpc.await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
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
