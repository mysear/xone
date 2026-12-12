use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{HeaderMap, Request, StatusCode, Uri},
    routing, Json, Router,
};
use rdkafka::{
    admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
    client::DefaultClientContext,
    producer::{FutureProducer, FutureRecord},
    ClientConfig, Offset, TopicPartitionList,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, RwLock,
    },
    time::{Duration, Instant},
};
use tower::ServiceExt;
use xone_domain::{Amount, Gap, Snapshot};
use xone_kafka_transport::{
    checkpoint::{Manifest, ManifestCursor, RecoveryCatalog, RemotePublication, CODEC},
    encode, encode_bootstrap, encode_frame, Bootstrap, KafkaProducer, Unit,
};
use xone_observability::now_ms;
use xone_quote_api::{Api, QuoteRequest};

#[path = "support/evm_snapshot.rs"]
mod evm_snapshot;
use evm_snapshot::{snapshot, CHAIN};

const TIMEOUT: Duration = Duration::from_secs(10);
type OwnerResponse = Arc<RwLock<Vec<u8>>>;
type Responses = BTreeMap<String, (&'static str, Vec<u8>)>;

fn publish(producer: &mut KafkaProducer, kind: &str, snapshot: Snapshot) -> Bootstrap {
    let unit = Unit {
        kind: kind.into(),
        snapshot,
        normalized_facts: None,
    };
    let cursor = producer.publish(&unit, || Ok(())).unwrap();
    Bootstrap {
        snapshot: unit.snapshot,
        cursor,
    }
}

fn append_block(producer: &mut KafkaProducer, boot: &Bootstrap) -> Bootstrap {
    let mut snapshot = boot.snapshot.clone();
    snapshot.reference.journal_seq += 1;
    snapshot.reference.block.number_or_slot += 1;
    snapshot.reference.block.parent_hash = snapshot.reference.block.hash;
    snapshot.reference.block.hash = format!("0x{:064x}", snapshot.reference.journal_seq);
    publish(producer, "BLOCK_COMMIT", snapshot)
}

async fn publish_begin(producer: &FutureProducer, topic: &str, snapshot: Snapshot) {
    let frames = encode(
        &Unit {
            kind: "ONLINE_BASELINE_COMMIT".into(),
            snapshot,
            normalized_facts: None,
        },
        1024,
    )
    .unwrap();
    let bytes = encode_frame(&frames[0]).unwrap();
    producer
        .send(
            FutureRecord::to(topic)
                .partition(0)
                .key(CHAIN)
                .payload(&bytes),
            TIMEOUT,
        )
        .await
        .unwrap();
}

async fn get(api: &Api, uri: &str) -> (StatusCode, String) {
    let response = api
        .handler()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

async fn assert_unready(api: &Api) {
    api.sync_sources().await;
    assert!(api.replica.last_reference(CHAIN).unwrap().is_none());
    assert_eq!(
        get(api, "/health/ready").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

async fn kafka_producer(label: &str) -> (ClientConfig, String, String, KafkaProducer) {
    let broker = std::env::var("XONE_TEST_KAFKA_BROKER").expect("isolated Kafka required");
    let topic = format!("quote-{label}-{}-{}", std::process::id(), now_ms());
    let kafka = ClientConfig::new()
        .set("bootstrap.servers", &broker)
        .set("allow.auto.create.topics", "false")
        .clone();
    let admin: AdminClient<DefaultClientContext> = kafka.create().unwrap();
    let admin_options = AdminOptions::new().request_timeout(Some(TIMEOUT));
    admin
        .create_topics(
            [&NewTopic::new(&topic, 1, TopicReplication::Fixed(1))],
            &admin_options,
        )
        .await
        .unwrap()
        .into_iter()
        .for_each(|result| {
            result.unwrap();
        });
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let ready = admin
                .inner()
                .fetch_metadata(Some(&topic), Duration::from_millis(250))
                .is_ok_and(|metadata| {
                    metadata.topics().iter().any(|t| {
                        t.name() == topic && t.partitions().iter().any(|p| p.leader() >= 0)
                    })
                });
            if ready {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("test topic leader did not become available");
    let producer = KafkaProducer::open(
        std::slice::from_ref(&broker),
        &topic,
        &topic,
        1024,
        1 << 20,
        TIMEOUT,
    )
    .unwrap();
    (kafka, broker, topic, producer)
}

fn config_for_chain(
    chain_key: &str,
    broker: String,
    topic: String,
    source: String,
) -> xone_config::ConfigSnapshot {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.config.chains.retain(|chain| chain.key == chain_key);
    cfg.config.journal.transport = "kafka".into();
    cfg.config.journal.kafka.brokers = vec![broker];
    cfg.config
        .journal
        .kafka
        .topics
        .insert(chain_key.into(), topic);
    cfg.config.journal.source_urls = vec![source];
    cfg.config.startup.max_baseline_age_ms = 60_000;
    cfg
}

fn config(broker: String, topic: String, source: String) -> xone_config::ConfigSnapshot {
    config_for_chain(CHAIN, broker, topic, source)
}

async fn delete_before(kafka: &ClientConfig, topic: &str, offset: i64) -> i64 {
    let admin: AdminClient<DefaultClientContext> = kafka.create().unwrap();
    let options = AdminOptions::new().request_timeout(Some(TIMEOUT));
    let mut offsets = TopicPartitionList::new();
    offsets
        .add_partition_offset(topic, 0, Offset::Offset(offset))
        .unwrap();
    let result = admin.delete_records(&offsets, &options).await.unwrap();
    let partition = result.find_partition(topic, 0).unwrap();
    partition.error().unwrap();
    let Offset::Offset(low) = partition.offset() else {
        panic!("expected an absolute low watermark");
    };
    low
}

fn checkpoint_objects(base_url: &str, boot: &Bootstrap) -> (RemotePublication, Responses) {
    let payload = encode_bootstrap(boot).unwrap();
    let manifest = Manifest {
        schema_version: 2,
        codec: CODEC.into(),
        reference: boot.snapshot.reference.clone(),
        cursor: manifest_cursor(boot),
        payload: "bootstrap.pb".into(),
        shard_sha256: String::new(),
        sha256: hex::encode(Sha256::digest(&payload)),
        size: payload.len() as u64,
    };
    let raw_manifest = serde_json::to_vec(&manifest).unwrap();
    let object_path = format!("/objects/public-v2/{}", manifest.sha256);
    let publication = RemotePublication {
        manifest_url: format!("{base_url}{object_path}/manifest.json"),
        manifest_sha256: hex::encode(Sha256::digest(&raw_manifest)),
        manifest,
    };
    let responses = Responses::from([
        (
            format!("{object_path}/manifest.json"),
            ("store-token", raw_manifest),
        ),
        (
            format!("{object_path}/bootstrap.pb"),
            ("store-token", payload),
        ),
    ]);
    (publication, responses)
}

fn manifest_cursor(boot: &Bootstrap) -> ManifestCursor {
    ManifestCursor {
        topic: boot.cursor.topic.clone(),
        partition: boot.cursor.partition,
        next_offset: boot.cursor.offset.to_string(),
    }
}

#[tokio::test]
#[ignore = "requires an isolated Kafka broker in XONE_TEST_KAFKA_BROKER"]
async fn cold_router_recovers_from_authenticated_peer_and_kafka_with_owner_offline() {
    let (_, broker, topic, mut producer) = kafka_producer("peer-checkpoint").await;
    let mut baseline = snapshot(1);
    baseline.history_gaps.push(Gap {
        from: 1,
        to: 99,
        reason: "HEAD_FIRST".into(),
    });
    let committed = publish(&mut producer, "ONLINE_BASELINE_COMMIT", baseline);
    let raw = encode_bootstrap(&committed).unwrap();
    let owner_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let owner = format!("http://{}", owner_listener.local_addr().unwrap());
    let owner_app = Router::new().route(
        "/internal/chains/evm:31337/bootstrap",
        routing::get(move || async { raw }),
    );
    let owner_task =
        tokio::spawn(async move { axum::serve(owner_listener, owner_app).await.unwrap() });

    let mut cfg = config(broker, topic, owner);
    cfg.token = "xone-isolated-peer-checkpoint".into();
    cfg.config.api.auth_token = cfg.token.clone();
    let peer = Api::new(cfg.clone()).unwrap();
    peer.sync_sources().await;
    assert_eq!(
        peer.replica.view(CHAIN).unwrap().reference,
        committed.snapshot.reference
    );
    let path = format!("/internal/chains/{CHAIN}/peer-checkpoint");
    let stalled_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_url = format!("http://{}", stalled_listener.local_addr().unwrap());
    let stalled_app = Router::new()
        .route(&path, routing::get(std::future::pending::<StatusCode>))
        .route(
            "/internal/chains/evm:31337/bootstrap",
            routing::get(std::future::pending::<StatusCode>),
        );
    let stalled_task = tokio::spawn(async move {
        axum::serve(stalled_listener, stalled_app).await.unwrap();
    });
    cfg.config.journal.request_timeout_ms = 15_000;
    cfg.config.journal.checkpoint_peer_urls = vec![stalled_url.clone()];
    cfg.config
        .journal
        .source_auth_tokens
        .insert(stalled_url.clone(), cfg.token.clone());
    let mut owner_failover_cfg = cfg.clone();
    owner_failover_cfg
        .config
        .journal
        .source_urls
        .insert(0, stalled_url.clone());
    let cold_with_owner = Api::new(owner_failover_cfg).unwrap();
    tokio::time::timeout(TIMEOUT, cold_with_owner.sync_sources())
        .await
        .expect("a stalled owner or peer delayed recovery from the healthy owner");
    assert_eq!(
        cold_with_owner.replica.view(CHAIN).unwrap().reference,
        committed.snapshot.reference
    );

    owner_task.abort();
    assert!(owner_task.await.unwrap_err().is_cancelled());

    let peer_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_url = format!("http://{}", peer_listener.local_addr().unwrap());
    let peer_app = peer.handler();
    let peer_task =
        tokio::spawn(async move { axum::serve(peer_listener, peer_app).await.unwrap() });
    assert_eq!(get(&peer, &path).await.0, StatusCode::UNAUTHORIZED);
    let invalid_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let invalid_url = format!("http://{}", invalid_listener.local_addr().unwrap());
    let mut invalid_cfg = cfg.clone();
    invalid_cfg.config.journal.checkpoint_peer_urls = vec![invalid_url.clone()];
    invalid_cfg
        .config
        .journal
        .source_auth_tokens
        .insert(invalid_url.clone(), cfg.token.clone());
    let invalid_candidate = Arc::new(RwLock::new(Value::Null));
    let response = invalid_candidate.clone();
    let invalid_app = Router::new().route(
        &path,
        routing::get(move || {
            let body = response.read().unwrap().clone();
            async move { Json(body) }
        }),
    );
    let invalid_task = tokio::spawn(async move {
        axum::serve(invalid_listener, invalid_app).await.unwrap();
    });
    let mut candidate =
        json!({"reference": committed.snapshot.reference, "cursor": committed.cursor});
    candidate["reference"]["block"]["chain_key"] = json!("evm:12345");
    *invalid_candidate.write().unwrap() = candidate;
    assert_unready(&Api::new(invalid_cfg.clone()).unwrap()).await;
    let mut candidate =
        json!({"reference": committed.snapshot.reference, "cursor": committed.cursor});
    candidate["reference"]["block"]["timestamp_ms"] = json!(now_ms().saturating_sub(120_000));
    *invalid_candidate.write().unwrap() = candidate;
    assert_unready(&Api::new(invalid_cfg.clone()).unwrap()).await;
    let mut candidate =
        json!({"reference": committed.snapshot.reference, "cursor": committed.cursor});
    candidate["reference"]["block"]["hash"] = json!(format!("0x{}", "ab".repeat(32)));
    *invalid_candidate.write().unwrap() = candidate;
    cfg.config
        .journal
        .checkpoint_peer_urls
        .push(invalid_url.clone());
    cfg.config
        .journal
        .source_auth_tokens
        .insert(invalid_url, cfg.token.clone());
    cfg.config
        .journal
        .checkpoint_peer_urls
        .push(peer_url.clone());
    cfg.config
        .journal
        .source_auth_tokens
        .insert(peer_url, cfg.token.clone());
    cfg.config.validate("dex-router").unwrap();
    let mut unauthenticated = cfg.config.clone();
    unauthenticated.journal.source_auth_tokens.clear();
    assert_eq!(
        unauthenticated.validate("dex-router").unwrap_err().0,
        "CHECKPOINT_PEER_CONFIG_INVALID"
    );

    let mut slow_owner_cfg = cfg.clone();
    slow_owner_cfg.config.journal.source_urls = vec![stalled_url];
    let cold = Api::new(slow_owner_cfg).unwrap();
    tokio::time::timeout(TIMEOUT, cold.sync_sources())
        .await
        .expect("a stalled owner or peer delayed recovery from the healthy peer");
    assert_eq!(get(&cold, "/health/ready").await.0, StatusCode::OK);
    let restored = cold.replica.view(CHAIN).unwrap();
    assert_eq!(restored.reference, committed.snapshot.reference);
    assert_eq!(restored.history_gaps, committed.snapshot.history_gaps);
    let pool = &restored.pools[0];
    let quote = cold
        .quote(QuoteRequest {
            chain_key: CHAIN.into(),
            kind: "EXACT_IN".into(),
            sell_token: pool.token0.clone(),
            buy_token: pool.token1.clone(),
            sell_amount: Amount::checked(1000u32.into()).unwrap(),
            caller: pool.token0.clone(),
            recipient: pool.token1.clone(),
            slippage_bps: 50,
            verification: "FAST".into(),
            state_policy: None,
            constraints: None,
        })
        .await
        .unwrap();
    assert_eq!(quote["grossBuyAmount"], "1992");
    assert_eq!(quote["snapshotRef"], json!(committed.snapshot.reference));

    let next = append_block(&mut producer, &committed);
    *invalid_candidate.write().unwrap() =
        json!({"reference": committed.snapshot.reference, "cursor": next.cursor});
    assert_unready(&Api::new(invalid_cfg.clone()).unwrap()).await;
    *invalid_candidate.write().unwrap() =
        json!({"reference": next.snapshot.reference, "cursor": next.cursor});
    let exact_peer = Api::new(invalid_cfg).unwrap();
    exact_peer.sync_sources().await;
    assert_eq!(
        exact_peer.replica.view(CHAIN).unwrap().reference,
        next.snapshot.reference
    );
    tokio::time::timeout(TIMEOUT, async {
        while cold.replica.view(CHAIN).unwrap().reference != next.snapshot.reference {
            cold.sync_sources().await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let catching_up = Api::new(cfg.clone()).unwrap();
    catching_up.sync_sources().await;
    assert_eq!(
        catching_up.replica.view(CHAIN).unwrap().reference,
        next.snapshot.reference
    );
    let mut revoked = next.snapshot;
    revoked.reference.journal_seq += 1;
    publish(&mut producer, "ONLINE_SCOPE_REVOKED", revoked);
    stalled_task.abort();
    assert!(stalled_task.await.unwrap_err().is_cancelled());
    assert_unready(&Api::new(cfg).unwrap()).await;
    invalid_task.abort();
    assert!(invalid_task.await.unwrap_err().is_cancelled());
    peer_task.abort();
}

#[tokio::test]
#[ignore = "requires an isolated Kafka broker in XONE_TEST_KAFKA_BROKER"]
async fn slow_chain_bootstrap_does_not_delay_healthy_chain_quotes_or_updates() {
    const SLOW_CHAIN: &str = "solana:localnet";
    let (_, broker, topic, mut producer) = kafka_producer("chain-isolation").await;
    let current = publish(&mut producer, "ONLINE_BASELINE_COMMIT", snapshot(1));
    let owner_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}", owner_listener.local_addr().unwrap());
    let slow_requested = Arc::new(tokio::sync::Notify::new());
    let slow_signal = slow_requested.clone();
    let bootstrap = encode_bootstrap(&current).unwrap();
    let owner = Router::new()
        .route(
            "/internal/chains/solana:localnet/bootstrap",
            routing::get(move || {
                let slow_signal = slow_signal.clone();
                async move {
                    slow_signal.notify_one();
                    std::future::pending::<StatusCode>().await
                }
            }),
        )
        .route(
            "/internal/chains/evm:31337/bootstrap",
            routing::get(move || async move { bootstrap }),
        );
    let owner_task = tokio::spawn(async move { axum::serve(owner_listener, owner).await.unwrap() });

    let mut cfg = config(broker, topic.clone(), source);
    let all_chains = xone_config::load("../../config/config-test.yaml", "dex-router")
        .unwrap()
        .config
        .chains;
    let slow_chain = all_chains
        .into_iter()
        .find(|c| c.key == SLOW_CHAIN)
        .unwrap();
    cfg.config.chains.insert(0, slow_chain);
    cfg.config
        .journal
        .kafka
        .topics
        .insert(SLOW_CHAIN.into(), format!("{topic}-slow"));
    cfg.config.journal.request_timeout_ms = 30_000;
    cfg.config.journal.poll_interval_ms = 100;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    cfg.config.api.listen = listener.local_addr().unwrap().to_string();
    drop(listener);
    let quote_url = format!("http://{}/v1/quote", cfg.config.api.listen);
    let token = cfg.token.clone();
    let api_task = tokio::spawn(xone_quote_api::run(cfg));

    tokio::time::timeout(TIMEOUT, slow_requested.notified())
        .await
        .expect("slow owner request did not start");
    let pool = &current.snapshot.pools[0];
    let body = json!({
        "chainKey": CHAIN, "kind": "EXACT_IN",
        "sellToken": pool.token0, "buyToken": pool.token1, "sellAmount": "1000",
        "caller": pool.token0, "recipient": pool.token0,
        "slippageBps": 50, "verification": "FAST"
    });
    let client = reqwest::Client::new();
    let wait_for_quote = |sequence: u64| {
        let (client, quote_url, token, body) = (&client, &quote_url, &token, &body);
        async move {
            tokio::time::timeout(TIMEOUT, async {
                loop {
                    if let Ok(response) = client
                        .post(quote_url)
                        .bearer_auth(token)
                        .json(body)
                        .send()
                        .await
                    {
                        if let Ok(response) = response.error_for_status() {
                            let quote: Value = response.json().await.unwrap();
                            if quote["snapshotRef"]["journal_seq"] == sequence {
                                return;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .expect("healthy chain did not quote while the slow chain was recovering");
        }
    };
    wait_for_quote(current.snapshot.reference.journal_seq).await;
    let next = append_block(&mut producer, &current);
    wait_for_quote(next.snapshot.reference.journal_seq).await;
    api_task.abort();
    owner_task.abort();
}

#[tokio::test]
#[ignore = "requires an isolated Kafka broker in XONE_TEST_KAFKA_BROKER"]
async fn expired_cursor_waits_for_current_owner_checkpoint() {
    let (kafka, broker, topic, mut producer) = kafka_producer("retention").await;
    let old = publish(&mut producer, "ONLINE_BASELINE_COMMIT", snapshot(1));
    let deleted = publish(&mut producer, "ONLINE_BASELINE_COMMIT", snapshot(2));
    // Include Kafka's transaction control record after the application COMMIT.
    let low = delete_before(&kafka, &topic, deleted.cursor.offset + 1).await;
    assert!(low > old.cursor.offset);
    println!("expired_cursor={} low_watermark={low}", old.cursor.offset);

    let owner: OwnerResponse = Arc::new(RwLock::new(encode_bootstrap(&old).unwrap()));
    let app = Router::new()
        .route(
            "/internal/chains/evm:31337/bootstrap",
            routing::get(|State(owner): State<OwnerResponse>| async move {
                owner.read().unwrap().clone()
            }),
        )
        .with_state(owner.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let api = Api::new(config(broker, topic.clone(), source)).unwrap();

    assert_unready(&api).await;
    for (sequence, kind) in [(3, "ONLINE_SCOPE_REVOKED"), (4, "REORG_BEGIN")] {
        publish(&mut producer, kind, snapshot(sequence));
        assert_unready(&api).await;
    }
    publish(&mut producer, "ONLINE_BASELINE_COMMIT", snapshot(5));
    assert_unready(&api).await;

    let raw_producer: FutureProducer = kafka.create().unwrap();
    publish_begin(&raw_producer, &topic, snapshot(6)).await;
    assert_unready(&api).await;

    let mut current = snapshot(7);
    current.history_gaps.push(Gap {
        from: 101,
        to: 699,
        reason: "RETENTION_EXPIRED".into(),
    });
    let current = publish(&mut producer, "ONLINE_BASELINE_COMMIT", current);
    *owner.write().unwrap() = encode_bootstrap(&current).unwrap();
    let cold = Api::new(api.config.as_ref().clone()).unwrap();
    cold.sync_sources().await;
    assert_eq!(get(&cold, "/health/ready").await.0, StatusCode::OK);
    let view = cold.replica.view(CHAIN).unwrap();
    assert_eq!(view.reference, current.snapshot.reference);
    let pool = &view.pools[0];
    let response = cold
        .handler()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/quote")
                .header("authorization", format!("Bearer {}", cold.config.token))
                .body(Body::from(
                    json!({
                        "chainKey": CHAIN, "kind": "EXACT_IN",
                        "sellToken": pool.token0, "buyToken": pool.token1, "sellAmount": "1000",
                        "caller": pool.token0, "recipient": pool.token0,
                        "slippageBps": 50, "verification": "FAST"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["quality"]["historyIndependent"], true);
    assert_eq!(
        body["quality"]["historyGaps"],
        json!(current.snapshot.history_gaps)
    );
    let (_, metrics) = get(&cold, "/metrics").await;
    for metric in [
        "xone_first_qualified_snapshot_seconds",
        "xone_first_successful_quote_seconds",
    ] {
        let label = format!("{metric}{{chain=\"{CHAIN}\"}}");
        assert!(
            metrics.lines().any(|line| line.starts_with(&label)),
            "{metrics}"
        );
        for line in metrics.lines().filter(|line| line.starts_with(&label)) {
            println!("{line}");
        }
    }
    let next = append_block(&mut producer, &current);
    tokio::time::timeout(TIMEOUT, async {
        loop {
            cold.sync_sources().await;
            let view = cold.replica.view(CHAIN).unwrap();
            if view.reference == next.snapshot.reference {
                assert_eq!(view.history_gaps, current.snapshot.history_gaps);
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("live journal continued from the owner checkpoint");

    // The owner response can still be in flight when the journal moves.
    let catching_up = Api::new(api.config.as_ref().clone()).unwrap();
    catching_up.sync_sources().await;
    assert_eq!(
        catching_up.replica.view(CHAIN).unwrap().reference,
        next.snapshot.reference
    );
    let mut revoked = next.snapshot;
    revoked.reference.journal_seq += 1;
    let revoked = publish(&mut producer, "ONLINE_SCOPE_REVOKED", revoked);
    assert_unready(&Api::new(api.config.as_ref().clone()).unwrap()).await;
    let mut reorg = revoked.snapshot;
    reorg.reference.journal_seq += 1;
    reorg.reference.canonical_epoch += 1;
    publish(&mut producer, "REORG_BEGIN", reorg);
    assert_unready(&Api::new(api.config.as_ref().clone()).unwrap()).await;

    let mut fresh = snapshot(11);
    fresh.reference.canonical_epoch = 2;
    let fresh = publish(&mut producer, "ONLINE_BASELINE_COMMIT", fresh);
    *owner.write().unwrap() = encode_bootstrap(&fresh).unwrap();
    publish_begin(&raw_producer, &topic, snapshot(12)).await;
    assert_unready(&Api::new(api.config.as_ref().clone()).unwrap()).await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires an isolated Kafka broker in XONE_TEST_KAFKA_BROKER"]
async fn attested_remote_checkpoint_follows_bounded_tail_and_respects_revocation() {
    let (_, broker, topic, mut producer) = kafka_producer("remote").await;
    let boot = publish(&mut producer, "ONLINE_BASELINE_COMMIT", snapshot(1));
    let head = append_block(&mut producer, &boot);
    let latest = append_block(&mut producer, &head);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let owner = format!("{base_url}/owner");
    let store = format!("{base_url}/objects");
    let (checkpoint, mut responses) = checkpoint_objects(&base_url, &boot);
    let recovery = RecoveryCatalog {
        schema_version: 2,
        checkpoint,
        head_cursor: manifest_cursor(&head),
        head_reference: head.snapshot.reference,
    };
    let mut stale = latest.clone();
    stale.snapshot.reference.block.timestamp_ms = now_ms().saturating_sub(120_000);
    let mut wrong = latest.clone();
    wrong.snapshot.reference.block.chain_key = "evm:1".into();
    wrong.snapshot.pools[0].chain_key = "evm:1".into();
    responses.extend([
        (
            format!("/owner/internal/chains/{CHAIN}/checkpoint-recovery-catalog"),
            ("owner-token", serde_json::to_vec(&recovery).unwrap()),
        ),
        (
            format!("/stale/internal/chains/{CHAIN}/bootstrap"),
            ("stale-token", encode_bootstrap(&stale).unwrap()),
        ),
        (
            format!("/wrong/internal/chains/{CHAIN}/bootstrap"),
            ("wrong-token", encode_bootstrap(&wrong).unwrap()),
        ),
    ]);
    let app = Router::new()
        .fallback(routing::get(
            |State(responses): State<Arc<Responses>>, uri: Uri, headers: HeaderMap| async move {
                let Some((token, body)) = responses.get(uri.path()) else {
                    return (StatusCode::NOT_FOUND, vec![]);
                };
                assert_eq!(headers["authorization"], format!("Bearer {token}"));
                (StatusCode::OK, body.clone())
            },
        ))
        .with_state(Arc::new(responses));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = config(broker, topic, owner.clone());
    let offline_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let offline = format!("http://{}", offline_listener.local_addr().unwrap());
    drop(offline_listener);
    cfg.config.journal.source_urls = vec![
        offline,
        format!("{base_url}/stale"),
        format!("{base_url}/wrong"),
        owner.clone(),
    ];
    cfg.config.journal.checkpoint_store = Some(xone_config::CheckpointStore {
        local_retention: None,
        local_budget: None,
        publish_interval_ms: 0,
        base_url: store.clone(),
        allow_plaintext_development: true,
    });
    cfg.config.journal.source_auth_tokens = BTreeMap::from([
        (owner, "owner-token".into()),
        (store, "store-token".into()),
        (format!("{base_url}/stale"), "stale-token".into()),
        (format!("{base_url}/wrong"), "wrong-token".into()),
    ]);
    let cold = Api::new(cfg.clone()).unwrap();
    cold.sync_sources().await;
    assert_eq!(
        cold.replica.view(CHAIN).unwrap().reference,
        latest.snapshot.reference
    );

    let mut revoked = latest.snapshot;
    revoked.reference.journal_seq += 1;
    publish(&mut producer, "ONLINE_SCOPE_REVOKED", revoked);
    assert_unready(&Api::new(cfg).unwrap()).await;
    server.abort();
}

#[tokio::test]
#[ignore = "requires an isolated Kafka broker in XONE_TEST_KAFKA_BROKER"]
async fn solana_cold_router_rejects_readable_checkpoint_below_kafka_retention() {
    const SOLANA: &str = "solana:localnet";
    let (kafka, broker, topic, mut producer) = kafka_producer("solana-retention").await;
    let mut baseline: Snapshot = serde_json::from_str(include_str!(
        "../../../test/fixtures/solana/baseline.json"
    ))
    .unwrap();
    baseline.reference.block.timestamp_ms = now_ms();
    let old = publish(&mut producer, "ONLINE_BASELINE_COMMIT", baseline);
    let mut tail = old.snapshot.clone();
    tail.reference.journal_seq += 1;
    tail.reference.block.number_or_slot += 1;
    tail.reference.block.parent_hash = tail.reference.block.hash;
    tail.reference.block.hash = bs58::encode([6u8; 32]).into_string();
    let head = publish(&mut producer, "BLOCK_COMMIT", tail);
    let low = delete_before(&kafka, &topic, head.cursor.offset + 1).await;
    assert!(low > head.cursor.offset && head.cursor.offset > old.cursor.offset);

    let head_slot = head.snapshot.reference.block.number_or_slot;
    let mut fresh = head.snapshot.clone();
    fresh.reference.journal_seq += 1;
    fresh.reference.writer_epoch += 1;
    fresh.reference.online_generation += 1;
    fresh.reference.block.number_or_slot += 9_000;
    fresh.reference.block.hash = bs58::encode([7u8; 32]).into_string();
    fresh.reference.block.parent_hash = bs58::encode([8u8; 32]).into_string();
    fresh.reference.block.timestamp_ms = now_ms();
    fresh.history_gaps.push(Gap {
        from: head_slot + 1,
        to: fresh.reference.block.number_or_slot - 1,
        reason: "HEAD_FIRST_HISTORY_DECOUPLED".into(),
    });
    let fresh = publish(&mut producer, "ONLINE_BASELINE_COMMIT", fresh);
    assert!(fresh.cursor.offset > low);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let owner = format!("{base_url}/owner");
    let store = format!("{base_url}/objects");
    let (checkpoint, mut responses) = checkpoint_objects(&base_url, &old);
    let recovery = RecoveryCatalog {
        schema_version: 2,
        checkpoint: checkpoint.clone(),
        head_cursor: manifest_cursor(&head),
        head_reference: head.snapshot.reference,
    };
    let owner_path = format!("/owner/internal/chains/{SOLANA}");
    responses.extend([
        (
            format!("{owner_path}/checkpoint-recovery-catalog"),
            ("owner-token", serde_json::to_vec(&recovery).unwrap()),
        ),
        (
            format!("{owner_path}/checkpoint-catalog"),
            ("owner-token", serde_json::to_vec(&checkpoint).unwrap()),
        ),
    ]);
    let current_ready = Arc::new(AtomicBool::new(false));
    let payload_reads = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            &format!("{owner_path}/bootstrap"),
            routing::get({
                let current_ready = current_ready.clone();
                let payload = encode_bootstrap(&fresh).unwrap();
                move |headers: HeaderMap| {
                    let payload = payload.clone();
                    let ready = current_ready.load(Ordering::SeqCst);
                    async move {
                        assert_eq!(headers["authorization"], "Bearer owner-token");
                        if ready {
                            (StatusCode::OK, payload)
                        } else {
                            (StatusCode::SERVICE_UNAVAILABLE, vec![])
                        }
                    }
                }
            }),
        )
        .fallback(routing::get({
            let payload_reads = payload_reads.clone();
            move |State(responses): State<Arc<Responses>>, uri: Uri, headers: HeaderMap| {
                let payload_reads = payload_reads.clone();
                async move {
                    let Some((token, body)) = responses.get(uri.path()) else {
                        return (StatusCode::NOT_FOUND, vec![]);
                    };
                    assert_eq!(headers["authorization"], format!("Bearer {token}"));
                    if uri.path().ends_with("/bootstrap.pb") {
                        payload_reads.fetch_add(1, Ordering::SeqCst);
                    }
                    (StatusCode::OK, body.clone())
                }
            }
        }))
        .with_state(Arc::new(responses));
    let owner_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = config_for_chain(SOLANA, broker, topic, owner.clone());
    cfg.config.journal.checkpoint_store = Some(xone_config::CheckpointStore {
        local_retention: None,
        local_budget: None,
        publish_interval_ms: 0,
        base_url: store.clone(),
        allow_plaintext_development: true,
    });
    cfg.config.journal.source_auth_tokens =
        BTreeMap::from([(owner, "owner-token".into()), (store, "store-token".into())]);
    let api = Api::new(cfg).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api_url = format!("http://{}", listener.local_addr().unwrap());
    let handler = api.handler();
    let router_task = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
    let client = reqwest::Client::builder().timeout(TIMEOUT).build().unwrap();
    let pool = &fresh.snapshot.pools[0];
    let caller = bs58::encode([9u8; 32]).into_string();
    let request = json!({
        "chainKey": SOLANA, "kind": "EXACT_IN",
        "sellToken": pool.token0, "buyToken": pool.token1, "sellAmount": "1000",
        "caller": caller, "recipient": caller,
        "slippageBps": 50, "verification": "FAST"
    });
    let quote = || {
        client
            .post(format!("{api_url}/v1/quote"))
            .bearer_auth(&api.config.token)
            .json(&request)
            .send()
    };

    api.sync_sources().await;
    assert_eq!(payload_reads.load(Ordering::SeqCst), 2);
    assert!(api.replica.last_reference(SOLANA).unwrap().is_none());
    let response = quote().await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"], "CHAIN_NOT_READY");

    let released = Instant::now();
    current_ready.store(true, Ordering::SeqCst);
    api.sync_sources().await;
    assert_eq!(get(&api, "/health/ready").await.0, StatusCode::OK);
    let response = quote().await.unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["snapshotRef"], json!(fresh.snapshot.reference));
    assert_eq!(body["verification"]["level"], "INDICATIVE");
    assert_eq!(body["quality"]["historyIndependent"], true);
    assert_eq!(
        body["quality"]["historyGaps"],
        json!(fresh.snapshot.history_gaps)
    );
    println!(
        "expired_cursor={} expired_head_cursor={} low_watermark={low} current_cursor={} current_slot={} first_fast_ms={}",
        old.cursor.offset,
        recovery.head_cursor.next_offset,
        fresh.cursor.offset,
        fresh.snapshot.reference.block.number_or_slot,
        released.elapsed().as_millis()
    );
    router_task.abort();
    owner_task.abort();
}
