use super::*;
use rdkafka::admin::{AdminClient, AdminOptions};
use rdkafka::client::DefaultClientContext;

#[tokio::test]
#[ignore = "requires an isolated local Kafka with an empty test.anchored-startup topic"]
async fn anchored_reader_waits_only_for_the_bound_committed_end() {
    let broker = std::env::var("XONE_TEST_KAFKA_BROKER").unwrap();
    assert!(broker
        .parse::<std::net::SocketAddr>()
        .unwrap()
        .ip()
        .is_loopback());
    let topic = "test.anchored-startup";
    let brokers = [broker];
    let connection = BrokerConnection::plaintext(&brokers);
    let timeout = Duration::from_secs(10);
    let consumer: BaseConsumer = connection
        .client_config()
        .set("group.id", "test.anchored-startup.observe")
        .set("enable.auto.commit", "false")
        .set("allow.auto.create.topics", "false")
        .set("isolation.level", "read_committed")
        .create()
        .unwrap();
    let marks = || consumer.fetch_watermarks(topic, 0, timeout).unwrap();
    assert_eq!(marks(), (0, 0));
    let id = topic_identity::describe(consumer.client(), topic, timeout).unwrap();
    let make = |name: &str| {
        let mut writer =
            KafkaProducer::open(&brokers, topic, name, 1024, 8 << 20, timeout).unwrap();
        assert_eq!(writer.observe_topic_id().unwrap(), id);
        writer
    };
    let pending = make("test.anchored-startup.pending");
    let mut writer = make("test.anchored-startup.baseline");
    pending.producer.begin_transaction().unwrap();
    pending
        .producer
        .send(
            BaseRecord::to(topic)
                .partition(0)
                .key("pending")
                .payload("not a journal unit"),
        )
        .unwrap();
    pending.producer.flush(timeout).unwrap();
    assert_eq!(pending.delivery.last.load(Ordering::Relaxed), 0);
    let baseline = Unit {
        kind: "ONLINE_BASELINE_COMMIT".into(),
        normalized_facts: None,
        snapshot: serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap(),
    };
    let cursor = writer.publish(&baseline, || Ok(())).unwrap();
    assert!(cursor.offset > 1);
    assert_eq!(marks(), (0, 0));
    let open = || {
        Reader::open_with_expected_topic_id(
            &connection,
            "test.anchored-startup.reader",
            &cursor,
            &baseline.snapshot.reference,
            8 << 20,
            4096,
            timeout,
            &id,
        )
    };
    assert_eq!(open().err().unwrap().0, "KAFKA_REANCHOR_REQUIRED");
    let boot = Bootstrap {
        cursor: cursor.clone(),
        snapshot: baseline.snapshot.clone(),
    };
    let cold = |candidate: &Bootstrap| {
        Reader::open_cold_checkpoint(
            &connection,
            "test.anchored-startup.cold",
            candidate,
            8 << 20,
            4096,
            timeout,
            Some(&id),
        )
    };
    assert_eq!(cold(&boot).err().unwrap().0, "KAFKA_REANCHOR_REQUIRED");

    // Release the transaction only after the production reader observed lag.
    // This avoids scheduling the abort relative to a wall-clock sleep.
    let mut released = false;
    let high = reader_startup_high(
        &consumer,
        &cursor,
        4096,
        Some(&id),
        topic_deadline(timeout).unwrap(),
        |delay| {
            if !released {
                assert_eq!(marks(), (0, 0));
                pending.producer.abort_transaction(timeout).unwrap();
                released = true;
            }
            std::thread::sleep(delay);
        },
    )
    .unwrap();
    assert!(released);
    // The baseline commit and the abort each add one control record.
    assert_eq!(high, cursor.offset + 2);
    let reader = cold(&boot).unwrap();
    assert_eq!(reader.cursor(), cursor);
    assert_eq!(reader.topic_id(), Some(id.as_str()));
    let seen = consumer_checkpoint_at_with_expected_topic_id(
        &connection,
        &cursor,
        8 << 20,
        4096,
        timeout,
        &id,
    )
    .unwrap();
    assert_eq!(seen.snapshot, baseline.snapshot);
    drop(reader);
    // A matching physical topic, reference and cursor do not prove that
    // the retained transaction has the same pool contents.
    let mut changed = boot.clone();
    changed.snapshot.pools[0].reserve0 = xone_domain::Amount::checked(17u64.into()).unwrap();
    assert_eq!(
        cold(&changed).err().unwrap().0,
        "KAFKA_CHECKPOINT_SNAPSHOT_UNATTESTED"
    );

    // Delete only the exact range created above, on the same isolated topic.
    let admin: AdminClient<DefaultClientContext> = connection.client_config().create().unwrap();
    let mut offsets = TopicPartitionList::new();
    offsets
        .add_partition_offset(topic, 0, Offset::Offset(high))
        .unwrap();
    assert_eq!(marks(), (0, high));
    topic_identity::verify(consumer.client(), topic, &id, timeout).unwrap();
    let result = admin
        .delete_records(
            &offsets,
            &AdminOptions::new().request_timeout(Some(timeout)),
        )
        .await
        .unwrap();
    assert_eq!(
        result.find_partition(topic, 0).unwrap().offset(),
        Offset::Offset(high)
    );
    assert_eq!(marks(), (high, high));
    assert_eq!(open().err().unwrap().0, "KAFKA_REANCHOR_REQUIRED");
    assert_eq!(cold(&boot).err().unwrap().0, "KAFKA_REANCHOR_REQUIRED");
}
