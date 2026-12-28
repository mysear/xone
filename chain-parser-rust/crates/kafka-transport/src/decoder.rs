//! Diagnostic delivery is independent of the canonical producer and its transactions.
use crate::BrokerConnection;
use rdkafka::{
    producer::{FutureProducer, FutureRecord},
    ClientConfig,
};
use std::{collections::BTreeMap, time::Duration};
use xone_domain::{err, Result};

pub const DECODER_TOPIC: &str = "deadletter.decoder.v1";
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Reject aliases before starting any canonical writer, without contacting Kafka.
pub fn validate_topics(canonical_topics: &BTreeMap<String, String>) -> Result<()> {
    if canonical_topics
        .values()
        .any(|topic| topic == DECODER_TOPIC)
    {
        return Err(err("DECODER_CANONICAL_TOPIC_CONFLICT"));
    }
    Ok(())
}

fn producer_config(connection: &BrokerConnection) -> ClientConfig {
    let mut config = connection.client_config();
    config
        .set("allow.auto.create.topics", "false")
        .set("acks", "all")
        .set("enable.idempotence", "true")
        .set("queue.buffering.max.messages", "16")
        .set(
            "delivery.timeout.ms",
            DELIVERY_TIMEOUT.as_millis().to_string(),
        );
    config
}

pub struct DecoderProducer(FutureProducer);

impl DecoderProducer {
    pub fn new(
        connection: &BrokerConnection,
        canonical_topics: &BTreeMap<String, String>,
    ) -> Result<Self> {
        validate_topics(canonical_topics)?;
        producer_config(connection)
            .create()
            .map(Self)
            .map_err(|_| err("KAFKA_CLIENT_CONFIG"))
    }

    /// An interrupted wait can still deliver. Only a successful delivery report
    /// authorizes the outbox to acknowledge this key.
    pub async fn publish(&self, key: &str, body: &[u8]) -> Result<()> {
        let record = FutureRecord::to(DECODER_TOPIC).key(key).payload(body);
        tokio::time::timeout(DELIVERY_TIMEOUT, self.0.send(record, Duration::ZERO))
            .await
            .map_err(|_| err("DECODER_DELIVERY_TIMEOUT"))?
            .map(|_| ())
            .map_err(|_| err("DECODER_DELIVERY_FAILED"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_conflict_on_any_chain_before_client_creation() {
        let mut topics = BTreeMap::from([("solana:main".into(), "canonical.solana".into())]);
        validate_topics(&topics).unwrap();
        topics.insert("evm:1".into(), "deadletter.decoder.v1".into());
        let result = DecoderProducer::new(&BrokerConnection::plaintext(&[]), &topics);
        assert_eq!(result.err().unwrap().0, "DECODER_CANONICAL_TOPIC_CONFLICT");
    }

    #[test]
    fn settings_are_isolated_bounded_and_nontransactional() {
        let connection = BrokerConnection::plaintext(&["broker:9092".into()]);
        let config = producer_config(&connection);
        config.create_native_config().unwrap();
        assert_eq!(config.get("bootstrap.servers"), Some("broker:9092"));
        assert_eq!(config.get("security.protocol"), Some("plaintext"));
        assert_eq!(config.get("acks"), Some("all"));
        assert_eq!(config.get("enable.idempotence"), Some("true"));
        assert_eq!(config.get("delivery.timeout.ms"), Some("10000"));
        assert_eq!(config.get("queue.buffering.max.messages"), Some("16"));
        assert_eq!(config.get("allow.auto.create.topics"), Some("false"));
        assert_eq!(config.get("transactional.id"), None);
        assert_eq!(connection.client_config().get("delivery.timeout.ms"), None);
    }

    #[tokio::test]
    #[ignore = "librdkafka mock broker requires a local listening socket"]
    async fn broker_receives_the_exact_diagnostic_key_and_body() {
        use rdkafka::{
            consumer::{BaseConsumer, Consumer},
            mocking::MockCluster,
            Message, Offset, TopicPartitionList,
        };

        let cluster = MockCluster::new(1).unwrap();
        cluster.create_topic(DECODER_TOPIC, 1, 1).unwrap();
        let connection = BrokerConnection::plaintext(&[cluster.bootstrap_servers()]);
        let producer = DecoderProducer::new(&connection, &BTreeMap::new()).unwrap();
        let key = "solana:main/abc";
        let body = br#"{"chain":"solana:main","event_id":"abc"}"#;
        producer.publish(key, body).await.unwrap();
        let consumer: BaseConsumer = connection
            .client_config()
            .set("group.id", "decoder-test")
            .set("enable.auto.commit", "false")
            .create()
            .unwrap();
        let mut partitions = TopicPartitionList::new();
        partitions
            .add_partition_offset("deadletter.decoder.v1", 0, Offset::Beginning)
            .unwrap();
        consumer.assign(&partitions).unwrap();
        let message = consumer.poll(DELIVERY_TIMEOUT).unwrap().unwrap();
        assert_eq!(message.key(), Some(key.as_bytes()));
        assert_eq!(message.payload(), Some(body.as_slice()));
    }
}
