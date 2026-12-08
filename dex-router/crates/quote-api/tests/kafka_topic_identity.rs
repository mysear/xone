use axum::{
    body::{to_bytes, Body},
    extract::{Path, State},
    http::{header::AUTHORIZATION, HeaderMap, Request, StatusCode},
    routing, Router,
};
use rdkafka::{
    admin::{AdminClient, AdminOptions, NewTopic, TopicReplication},
    client::DefaultClientContext,
    ClientConfig,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tower::ServiceExt;
use xone_domain::Snapshot;
use xone_kafka_transport::{
    consumer_checkpoint_at_with_expected_topic_id, consumer_topic_id, encode_bootstrap, Bootstrap,
    BrokerConnection, KafkaProducer, Reader, Unit,
};
use xone_observability::now_ms;
use xone_quote_api::Api;

#[path = "support/evm_snapshot.rs"]
mod evm_snapshot;
use evm_snapshot::{snapshot, CHAIN};

const SECONDARY: &str = "solana:localnet";
const OWNER_TOKEN: &str = "xone-isolated-topic-identity-owner";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 1 << 20;
const MAX_RECORDS: usize = 512;

struct Owner {
    checkpoints: BTreeMap<&'static str, Vec<u8>>,
    affected_reads: AtomicUsize,
}

async fn owner_bootstrap(
    State(owner): State<Arc<Owner>>,
    Path(chain): Path<String>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    if headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        != Some(concat!("Bearer ", "xone-isolated-topic-identity-owner"))
    {
        return (StatusCode::UNAUTHORIZED, Vec::new());
    }
    let Some(boot) = owner.checkpoints.get(chain.as_str()) else {
        return (StatusCode::NOT_FOUND, Vec::new());
    };
    if chain == CHAIN {
        owner.affected_reads.fetch_add(1, Ordering::Relaxed);
    }
    (StatusCode::OK, boot.clone())
}

async fn create_topic(admin: &AdminClient<DefaultClientContext>, name: &str) {
    let options = AdminOptions::new().request_timeout(Some(TIMEOUT));
    let topics = [NewTopic::new(name, 1, TopicReplication::Fixed(1))];
    let result = admin.create_topics(&topics, &options).await.unwrap();
    assert_eq!(result, vec![Ok(name.to_owned())]);
}

async fn wait_for_topic_identity(
    connection: &BrokerConnection,
    topic: &str,
    previous: Option<&str>,
) -> String {
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if let Ok(Some(id)) = consumer_topic_id(connection, topic, Duration::from_millis(350)) {
                if Some(id.as_str()) != previous {
                    return id;
                }
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("Kafka did not publish the expected fresh topic UUID")
}

async fn delete_topic(admin: &AdminClient<DefaultClientContext>, name: &str) {
    let options = AdminOptions::new().request_timeout(Some(TIMEOUT));
    let result = admin.delete_topics(&[name], &options).await.unwrap();
    assert_eq!(result, vec![Ok(name.to_owned())]);
    tokio::time::timeout(TIMEOUT, async {
        loop {
            if admin
                .inner()
                .fetch_metadata(None, Duration::from_millis(350))
                .is_ok_and(|metadata| metadata.topics().iter().all(|topic| topic.name() != name))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("Kafka did not remove the original topic")
}

fn producer(brokers: &[String], topic: &str) -> KafkaProducer {
    KafkaProducer::open(brokers, topic, topic, MAX_BYTES, MAX_BYTES, TIMEOUT).unwrap()
}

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

fn next_snapshot(boot: &Bootstrap, hash: String) -> Snapshot {
    let mut snapshot = boot.snapshot.clone();
    let reference = &mut snapshot.reference;
    reference.journal_seq += 1;
    reference.block.number_or_slot += 1;
    reference.block.parent_hash = reference.block.hash.clone();
    reference.block.hash = hash;
    reference.block.timestamp_ms = now_ms();
    snapshot
}

async fn router_status(api: &Api, chain: &str, token: &str) -> (StatusCode, Value) {
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .uri(format!("/internal/chains/{chain}/status"))
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), MAX_BYTES).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn assert_ready(api: &Api, boot: &Bootstrap, token: &str) {
    let (status, body) = router_status(api, &boot.snapshot.reference.block.chain_key, token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ready"], true);
    assert_eq!(body["snapshot_ref"], json!(boot.snapshot.reference));
}

#[tokio::test]
#[ignore = "requires an isolated Kafka broker in XONE_TEST_KAFKA_BROKER"]
async fn router_fences_real_same_name_kafka_replacement_with_an_intact_logical_history() {
    let broker = std::env::var("XONE_TEST_KAFKA_BROKER").expect("isolated Kafka required");
    let brokers = vec![broker.clone()];
    let connection = BrokerConnection::plaintext(&brokers);
    let admin: AdminClient<DefaultClientContext> = ClientConfig::new()
        .set("bootstrap.servers", &broker)
        .set("allow.auto.create.topics", "false")
        .create()
        .unwrap();
    let suffix = format!("{}-{}", std::process::id(), now_ms());
    let affected_topic = format!("router-topic-identity-affected-{suffix}");
    let secondary_topic = format!("router-topic-identity-secondary-{suffix}");
    create_topic(&admin, &affected_topic).await;
    create_topic(&admin, &secondary_topic).await;
    let original_id = wait_for_topic_identity(&connection, &affected_topic, None).await;
    let secondary_id = wait_for_topic_identity(&connection, &secondary_topic, None).await;
    assert_ne!(original_id, secondary_id);

    let mut original_producer = producer(&brokers, &affected_topic);
    let mut secondary_producer = producer(&brokers, &secondary_topic);
    let original = publish(
        &mut original_producer,
        "ONLINE_BASELINE_COMMIT",
        snapshot(1),
    );
    let mut secondary: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap();
    secondary.reference.block.timestamp_ms = now_ms();
    let secondary = publish(&mut secondary_producer, "ONLINE_BASELINE_COMMIT", secondary);

    let owner = Arc::new(Owner {
        checkpoints: BTreeMap::from([
            (CHAIN, encode_bootstrap(&original).unwrap()),
            (SECONDARY, encode_bootstrap(&secondary).unwrap()),
        ]),
        affected_reads: AtomicUsize::new(0),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/internal/chains/{chain}/bootstrap",
            routing::get(owner_bootstrap),
        )
        .with_state(owner.clone());
    let owner_task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.config
        .chains
        .retain(|chain| matches!(chain.key.as_str(), CHAIN | SECONDARY));
    cfg.config.journal.transport = "kafka".into();
    cfg.config.journal.kafka.brokers = brokers.clone();
    cfg.config.journal.kafka.topics = BTreeMap::from([
        (CHAIN.into(), affected_topic.clone()),
        (SECONDARY.into(), secondary_topic.clone()),
    ]);
    cfg.config.journal.source_urls = vec![source.clone()];
    cfg.config.journal.source_auth_tokens = BTreeMap::from([(source, OWNER_TOKEN.into())]);
    cfg.config.journal.request_timeout_ms = 5_000;
    cfg.config.startup.max_baseline_age_ms = 120_000;
    cfg.config.routing.max_state_age_ms = 120_000;
    let token = cfg.token.clone();
    let api = Api::new(cfg).unwrap();
    api.sync_sources().await;
    assert_ready(&api, &original, &token).await;
    assert_ready(&api, &secondary, &token).await;
    let original_reads = owner.affected_reads.load(Ordering::Relaxed);
    assert!(original_reads > 0);

    let open_reader = |id: &str| {
        Reader::open_with_expected_topic_id(
            &connection,
            "topic-identity-independent-reader",
            &original.cursor,
            &original.snapshot.reference,
            MAX_BYTES,
            MAX_RECORDS,
            TIMEOUT,
            id,
        )
    };
    let original_reader = open_reader(&original_id).unwrap();
    assert_eq!(original_reader.topic_id(), Some(original_id.as_str()));
    drop(original_producer);
    delete_topic(&admin, &affected_topic).await;
    create_topic(&admin, &affected_topic).await;
    let replacement_id =
        wait_for_topic_identity(&connection, &affected_topic, Some(&original_id)).await;
    assert_ne!(replacement_id, original_id);
    let mut replacement_producer = producer(&brokers, &affected_topic);
    let replacement = publish(
        &mut replacement_producer,
        "ONLINE_BASELINE_COMMIT",
        original.snapshot.clone(),
    );
    assert_eq!(replacement.cursor, original.cursor);
    assert_eq!(
        encode_bootstrap(&replacement).unwrap(),
        owner.checkpoints[CHAIN]
    );
    let successor = publish(
        &mut replacement_producer,
        "BLOCK_COMMIT",
        next_snapshot(&replacement, format!("0x{:064x}", 2)),
    );
    let secondary_hash = bs58::encode([27u8; 32]).into_string();
    let secondary_next = publish(
        &mut secondary_producer,
        "BLOCK_COMMIT",
        next_snapshot(&secondary, secondary_hash),
    );

    let anchor = consumer_checkpoint_at_with_expected_topic_id(
        &connection,
        &original.cursor,
        MAX_BYTES,
        MAX_RECORDS,
        TIMEOUT,
        &replacement_id,
    )
    .unwrap();
    assert_eq!(anchor.snapshot.reference, original.snapshot.reference);
    let mut fresh_reader = open_reader(&replacement_id).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    let replacement_unit = loop {
        assert!(
            Instant::now() < deadline,
            "read_committed replacement successor not readable"
        );
        if let Some(unit) = fresh_reader.poll(Duration::from_millis(100)).unwrap() {
            break unit;
        }
    };
    assert_eq!(
        replacement_unit.snapshot.reference,
        successor.snapshot.reference
    );
    assert_eq!(fresh_reader.cursor(), successor.cursor);
    assert_eq!(
        original_reader.verify_topic_id(TIMEOUT).unwrap_err().0,
        "KAFKA_TOPIC_ID_CHANGED"
    );
    assert_eq!(
        open_reader(&original_id).err().unwrap().0,
        "KAFKA_TOPIC_ID_CHANGED"
    );

    api.sync_sources().await;
    let (status, body) = router_status(&api, CHAIN, &token).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "CHAIN_NOT_READY");
    assert!(body.get("snapshot_ref").is_none());
    let deadline = Instant::now() + TIMEOUT;
    loop {
        api.sync_sources().await;
        let (status, body) = router_status(&api, CHAIN, &token).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.get("snapshot_ref").is_none());
        let (status, body) = router_status(&api, SECONDARY, &token).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ready"], true);
        if body["snapshot_ref"] == json!(secondary_next.snapshot.reference) {
            break;
        }
        assert_eq!(body["snapshot_ref"], json!(secondary.snapshot.reference));
        assert!(
            Instant::now() < deadline,
            "unaffected chain did not advance"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    for _ in 0..2 {
        api.sync_sources().await;
        let (status, body) = router_status(&api, CHAIN, &token).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert!(body.get("snapshot_ref").is_none());
        assert_ready(&api, &secondary_next, &token).await;
    }
    assert!(
        owner.affected_reads.load(Ordering::Relaxed) > original_reads,
        "the Router never retried the old authenticated owner checkpoint"
    );
    assert_eq!(
        consumer_topic_id(&connection, &secondary_topic, TIMEOUT)
            .unwrap()
            .as_deref(),
        Some(secondary_id.as_str())
    );
    owner_task.abort();
}
