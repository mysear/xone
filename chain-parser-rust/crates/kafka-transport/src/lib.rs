pub mod checkpoint;
mod connection;
pub mod decoder;
mod topic_identity;
pub use connection::BrokerConnection;
use prost::Message as ProstMessage;
use rdkafka::{
    consumer::{BaseConsumer, Consumer},
    error::{KafkaError, RDKafkaErrorCode},
    producer::{BaseProducer, BaseRecord, DeliveryResult, Producer, ProducerContext},
    util::Timeout,
    Message, Offset, TopicPartitionList,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use xone_domain::{err, Result, Snapshot, SnapshotRef};
use xone_domain::{wire, wire_conversion as wc};

const ABORT_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(2);
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub topic: String,
    pub partition: i32,
    pub offset: i64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_facts: Option<xone_domain::facts::FactBatch>,
    pub kind: String,
    pub snapshot: Snapshot,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bootstrap {
    pub snapshot: Snapshot,
    pub cursor: Cursor,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Frame {
    pub schema_version: u32,
    pub unit_id: String,
    pub kind: String,
    pub reference: SnapshotRef,
    pub payload_sha256: String,
    pub payload_bytes: u64,
    pub chunk_count: u32,
    pub chunk_index: u32,
    pub data_hex: String,
}
fn valid_kind(kind: &str) -> bool {
    [
        "ONLINE_BASELINE_COMMIT",
        "BLOCK_COMMIT",
        "REORG_COMMIT",
        "REORG_BEGIN",
        "ONLINE_SCOPE_REVOKED",
    ]
    .contains(&kind)
}
pub fn encode(unit: &Unit, chunk_bytes: usize) -> Result<Vec<Frame>> {
    if !(1024..=1048576).contains(&chunk_bytes) || !valid_kind(&unit.kind) {
        return Err(err("JOURNAL_CHUNK_OR_KIND"));
    }
    unit.snapshot.validate(
        &unit.snapshot.reference.owner_service,
        unit.snapshot.reference.owner_assignment_version,
    )?;
    let b = encode_unit(unit)?;
    if b.len() > 64 << 20 {
        return Err(err("JOURNAL_UNIT_LIMIT"));
    }
    let r = &unit.snapshot.reference;
    let count = b.len().div_ceil(chunk_bytes);
    let base = Frame {
        schema_version: 1,
        unit_id: format!(
            "{}/{}/{}/{}",
            r.block.chain_key, r.owner_assignment_version, r.writer_epoch, r.journal_seq
        ),
        kind: "BEGIN".into(),
        reference: r.clone(),
        payload_sha256: hex::encode(Sha256::digest(&b)),
        payload_bytes: b.len() as u64,
        chunk_count: count as u32,
        chunk_index: 0,
        data_hex: String::new(),
    };
    let mut frames = vec![base.clone()];
    for (i, part) in b.chunks(chunk_bytes).enumerate() {
        let mut f = base.clone();
        f.kind = "CHUNK".into();
        f.chunk_index = i as u32;
        f.data_hex = hex::encode(part);
        frames.push(f);
    }
    let mut commit = base;
    commit.kind = "COMMIT".into();
    frames.push(commit);
    Ok(frames)
}
pub struct Assembler {
    max_bytes: usize,
    begin: Option<Frame>,
    bytes: Vec<u8>,
    next: u32,
}
impl Assembler {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            begin: None,
            bytes: Vec::new(),
            next: 0,
        }
    }
    pub fn in_progress(&self) -> bool {
        self.begin.is_some()
    }
    pub fn reset(&mut self) {
        self.begin = None;
        self.bytes.clear();
        self.next = 0;
    }
    pub fn push(&mut self, f: Frame) -> Result<Option<Unit>> {
        let r = self.push_inner(f);
        if r.is_err() {
            self.reset();
        }
        r
    }
    fn push_inner(&mut self, f: Frame) -> Result<Option<Unit>> {
        if f.schema_version != 1
            || f.payload_bytes == 0
            || f.payload_bytes > self.max_bytes as u64
            || f.chunk_count == 0
            || f.chunk_count > 65536
        {
            return Err(err("JOURNAL_FRAME_INVALID"));
        }
        if f.kind == "BEGIN" {
            if self.begin.is_some() || !f.data_hex.is_empty() || f.chunk_index != 0 {
                return Err(err("JOURNAL_INTERLEAVED_BEGIN"));
            }
            self.begin = Some(f);
            return Ok(None);
        }
        let b = self
            .begin
            .as_ref()
            .ok_or_else(|| err("JOURNAL_BEGIN_REQUIRED"))?;
        if f.unit_id != b.unit_id
            || f.reference != b.reference
            || f.payload_sha256 != b.payload_sha256
            || f.payload_bytes != b.payload_bytes
            || f.chunk_count != b.chunk_count
        {
            return Err(err("JOURNAL_FRAME_IDENTITY"));
        }
        match f.kind.as_str() {
            "CHUNK" => {
                if f.chunk_index != self.next || self.next >= f.chunk_count {
                    return Err(err("JOURNAL_CHUNK_SEQUENCE"));
                }
                if f.data_hex.len() > 2 * self.max_bytes {
                    return Err(err("JOURNAL_CHUNK_SIZE"));
                }
                let raw = hex::decode(&f.data_hex).map_err(|_| err("JOURNAL_CHUNK_HEX"))?;
                if raw.is_empty() || self.bytes.len() + raw.len() > f.payload_bytes as usize {
                    return Err(err("JOURNAL_CHUNK_SIZE"));
                }
                self.bytes.extend(raw);
                self.next += 1;
                Ok(None)
            }
            "COMMIT" => {
                if self.next != f.chunk_count
                    || self.bytes.len() != f.payload_bytes as usize
                    || !f.data_hex.is_empty()
                {
                    return Err(err("JOURNAL_INCOMPLETE_COMMIT"));
                }
                if hex::encode(Sha256::digest(&self.bytes)) != f.payload_sha256 {
                    return Err(err("JOURNAL_PAYLOAD_CHECKSUM"));
                }
                let unit = decode_unit(&self.bytes)?;
                if unit.snapshot.reference != f.reference || !valid_kind(&unit.kind) {
                    return Err(err("JOURNAL_PAYLOAD_IDENTITY"));
                }
                unit.snapshot.validate(
                    &f.reference.owner_service,
                    f.reference.owner_assignment_version,
                )?;
                self.reset();
                Ok(Some(unit))
            }
            _ => Err(err("JOURNAL_FRAME_KIND")),
        }
    }
}
/// Dedicated producer/partition. Any publication failure seals the session; only a new lease may reopen it.
#[derive(Clone, Default)]
struct Delivery {
    last: Arc<AtomicI64>,
    failed: Arc<AtomicBool>,
}
impl rdkafka::client::ClientContext for Delivery {}
impl ProducerContext for Delivery {
    type DeliveryOpaque = ();
    fn delivery(&self, result: &DeliveryResult, _: ()) {
        match result {
            Ok(message) => {
                self.last.fetch_max(message.offset(), Ordering::Relaxed);
            }
            Err(_) => {
                self.failed.store(true, Ordering::Relaxed);
            }
        }
    }
}
pub struct KafkaProducer {
    producer: BaseProducer<Delivery>,
    delivery: Delivery,
    topic: String,
    topic_id: Option<String>,
    chunk_bytes: usize,
    max_bytes: usize,
    timeout: Duration,
    sealed: bool,
}
impl KafkaProducer {
    /// Seal this producer and make a bounded best effort to finish a failed
    /// transaction. The publication error remains the caller-visible error.
    /// The abort is deliberately capped at two seconds, matching the Go
    /// transport and keeping lease-loss cleanup below the commit margin.
    fn abort_failed_transaction<T>(&mut self, error: xone_domain::Error) -> Result<T> {
        self.sealed = true;
        let timeout = self.timeout.min(ABORT_TRANSACTION_TIMEOUT);
        let _ = self.producer.abort_transaction(Timeout::After(timeout));
        Err(error)
    }

    pub fn open(
        brokers: &[String],
        topic: &str,
        transaction_id: &str,
        chunk_bytes: usize,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<Self> {
        Self::open_with_connection(
            &BrokerConnection::plaintext(brokers),
            topic,
            transaction_id,
            chunk_bytes,
            max_bytes,
            timeout,
        )
    }

    pub fn open_with_connection(
        connection: &BrokerConnection,
        topic: &str,
        transaction_id: &str,
        chunk_bytes: usize,
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<Self> {
        let delivery = Delivery::default();
        let producer: BaseProducer<Delivery> = connection
            .client_config()
            .set("transactional.id", transaction_id)
            .set("transaction.timeout.ms", timeout.as_millis().to_string())
            .set("enable.idempotence", "true")
            .set("acks", "all")
            .set("compression.type", "none")
            .set("allow.auto.create.topics", "false")
            .create_with_context(delivery.clone())
            .map_err(|_| err("KAFKA_CLIENT_CONFIG"))?;
        validate_topic(producer.client(), topic, timeout)?;
        producer
            .init_transactions(Timeout::After(timeout))
            .map_err(|_| err("KAFKA_INIT_TRANSACTIONS"))?;
        Ok(Self {
            producer,
            delivery,
            topic: topic.into(),
            topic_id: None,
            chunk_bytes,
            max_bytes,
            timeout,
            sealed: false,
        })
    }

    /// Observe the UUID through the configured producer client. Once observed,
    /// this instance accepts only that UUID on later observations.
    pub fn observe_topic_id(&mut self) -> Result<String> {
        let observation =
            topic_identity::describe(self.producer.client(), &self.topic, self.timeout).and_then(
                |observed| {
                    if self
                        .topic_id
                        .as_ref()
                        .is_some_and(|expected| *expected != observed)
                    {
                        return Err(err("KAFKA_TOPIC_ID_CHANGED"));
                    }
                    Ok(observed)
                },
            );
        match observation {
            Ok(observed) => {
                self.topic_id = Some(observed.clone());
                Ok(observed)
            }
            Err(error) => {
                self.sealed = true;
                Err(error)
            }
        }
    }

    /// Prove the last projected Unit has been removed along with exactly
    /// its one Kafka transaction marker. Use the already fenced producer's
    /// connection and independently query the stable and physical ends.
    pub fn verify_fully_expired_floor(&self, next_offset: i64) -> Result<()> {
        use rdkafka::bindings::rd_kafka_IsolationLevel_t::{
            RD_KAFKA_ISOLATION_LEVEL_READ_COMMITTED as COMMITTED,
            RD_KAFKA_ISOLATION_LEVEL_READ_UNCOMMITTED as UNCOMMITTED,
        };

        let expected = next_offset.checked_add(1).filter(|_| next_offset > 0)
            .ok_or_else(|| err("JOURNAL_COMMITTED_FLOOR_MISSING"))?;
        let id = self.topic_id.as_deref().ok_or_else(|| err("KAFKA_TOPIC_ID_UNAVAILABLE"))?;
        let deadline = topic_deadline(self.timeout)?;
        let client = self.producer.client();
        topic_identity::verify(client, &self.topic, id, topic_remaining(deadline)?)?;
        let mut leader_epoch = None;
        for (offset, isolation) in [
            (Offset::Beginning, UNCOMMITTED),
            (Offset::End, COMMITTED),
            (Offset::End, UNCOMMITTED),
            (Offset::Beginning, UNCOMMITTED),
        ] {
            let (position, epoch) = topic_identity::list_offset(client, &self.topic, offset, isolation, topic_remaining(deadline)?)?;
            if position != expected || matches!((leader_epoch, epoch), (Some(first), Some(current)) if first != current) {
                return Err(err("JOURNAL_COMMITTED_FLOOR_MISSING"));
            }
            leader_epoch = leader_epoch.or(epoch);
        }
        topic_identity::verify(client, &self.topic, id, topic_remaining(deadline)?)
    }

    pub fn publish(
        &mut self,
        unit: &Unit,
        before_commit: impl Fn() -> Result<()>,
    ) -> Result<Cursor> {
        self.publish_with_checkpoint(unit, None, before_commit)
    }

    pub fn publish_with_checkpoint(
        &mut self,
        unit: &Unit,
        notice: Option<&checkpoint::notice::Notice>,
        before_commit: impl Fn() -> Result<()>,
    ) -> Result<Cursor> {
        use rdkafka::message::{Header, OwnedHeaders};
        let mut announcement = notice
            .map(|n| n.encode(&unit.snapshot.reference))
            .transpose()?
            .flatten();
        if self.sealed {
            return Err(err("KAFKA_SESSION_SEALED"));
        }
        before_commit()?;
        let bound = self.topic_id.is_some();
        if bound {
            self.observe_topic_id()?;
        } else {
            validate_topic(self.producer.client(), &self.topic, self.timeout)?;
        }
        let frames = encode(unit, self.chunk_bytes)?;
        let bootstrap = wire::OwnerBootstrap {
            snapshot: Some(wc::snapshot_to_proto(&unit.snapshot)?),
            cursor: Some(capacity_cursor(&self.topic)?),
        };
        check_payload_lengths(
            frames[0].payload_bytes as usize,
            bootstrap.encoded_len(),
            self.max_bytes,
        )?;
        self.delivery.last.store(-1, Ordering::Relaxed);
        self.delivery.failed.store(false, Ordering::Relaxed);
        self.producer
            .begin_transaction()
            .map_err(|_| err("KAFKA_BEGIN_TRANSACTION"))?;
        for f in frames {
            let bytes = match encode_frame(&f) {
                Ok(bytes) => bytes,
                Err(error) => return self.abort_failed_transaction(error),
            };
            let mut record = BaseRecord::to(&self.topic)
                .partition(0)
                .key(&f.reference.block.chain_key)
                .payload(&bytes);
            if let Some(raw) = announcement.take() {
                record = record.headers(OwnedHeaders::new().insert(Header {
                    key: checkpoint::notice::HEADER,
                    value: Some(raw.as_slice()),
                }));
            }
            if self.producer.send(record).is_err() {
                return self.abort_failed_transaction(err("KAFKA_QUEUE_FAILED"));
            }
        }
        if self.producer.flush(Timeout::After(self.timeout)).is_err()
            || self.delivery.failed.load(Ordering::Relaxed)
        {
            return self.abort_failed_transaction(err("KAFKA_PRODUCE_FAILED"));
        }
        if bound {
            if let Err(error) = self.observe_topic_id() {
                return self.abort_failed_transaction(error);
            }
        }
        if let Err(e) = before_commit() {
            return self.abort_failed_transaction(e);
        }
        if self
            .producer
            .commit_transaction(Timeout::After(self.timeout))
            .is_err()
        {
            self.sealed = true;
            return Err(err("KAFKA_COMMIT_OUTCOME_UNKNOWN"));
        }
        // Kafka's Produce request still names the topic. Do not expose the
        // commit cursor if broker metadata changed during the transaction.
        if bound && self.observe_topic_id().is_err() {
            return Err(err("KAFKA_TOPIC_ID_COMMIT_OUTCOME_UNKNOWN"));
        }
        let offset = self.delivery.last.load(Ordering::Relaxed);
        if offset < 0 {
            self.sealed = true;
            return Err(err("KAFKA_COMMIT_CURSOR"));
        }
        Ok(Cursor {
            topic: self.topic.clone(),
            partition: 0,
            offset: offset + 1,
        })
    }
}
fn validate_topic<C: rdkafka::client::ClientContext>(
    client: &rdkafka::client::Client<C>,
    topic: &str,
    timeout: Duration,
) -> Result<()> {
    let metadata = client
        .fetch_metadata(Some(topic), Timeout::After(timeout))
        .map_err(|_| err("KAFKA_METADATA"))?;
    let topics = metadata.topics();
    if topics.len() != 1
        || topics[0].error().is_some()
        || topics[0].partitions().len() != 1
        || topics[0].partitions()[0].id() != 0
    {
        return Err(err("KAFKA_REQUIRES_SINGLE_PARTITION"));
    }
    Ok(())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayAnchor {
    Checkpoint,
    Baseline,
    Reorg,
}

pub struct Reader {
    consumer: BaseConsumer,
    topic: String,
    topic_id: Option<String>,
    topic_replaced: AtomicBool,
    assembler: Assembler,
    next_offset: i64,
    startup_high: i64,
    max_tail: i64,
    fence: ReaderFence,
    position: Option<UnitPosition>,
    startup_tail: Option<(ReplayAnchor, u64, u64)>,
}

enum ReaderFence {
    Sequence(u64),
    Anchored(SnapshotRef),
    Standby(SnapshotRef),
}

impl ReaderFence {
    fn advance(&mut self, unit: &Unit) -> Result<()> {
        let next = &unit.snapshot.reference;
        match self {
            Self::Sequence(last) => {
                if *last != 0
                    && last
                        .checked_add(1)
                        .ok_or_else(|| err("JOURNAL_SEQUENCE_OVERFLOW"))?
                        != next.journal_seq
                {
                    return Err(err("JOURNAL_SEQUENCE_GAP"));
                }
                *last = next.journal_seq;
            }
            Self::Anchored(reference) => {
                validate_transition(reference, unit)?;
                reference.clone_from(next);
            }
            Self::Standby(reference) => {
                // The mirror maintains the complete previous unit and checks
                // a repeated sequence against its exact payload.
                if reference != next {
                    validate_transition(reference, unit)?;
                    reference.clone_from(next);
                }
            }
        }
        Ok(())
    }
}

// EndTxn can return before the committed end seen by a new reader catches
// up to the published cursor. Recheck only this one-sided race; a missing
// prefix, a regressing end, or excessive tail always requires a new anchor.
fn startup_high(
    offset: i64,
    max_tail: usize,
    (mut low, mut high): (i64, i64),
    anchored_topic: Option<&str>,
    mut recheck: impl FnMut(&str, Duration) -> Result<(i64, i64)>,
) -> Result<i64> {
    let mut delays = [5, 15, 30, 50].into_iter();
    loop {
        if low < 0 || low > high || offset < low || high.saturating_sub(offset) > max_tail as i64 {
            return Err(err("KAFKA_REANCHOR_REQUIRED"));
        }
        if offset <= high {
            return Ok(high);
        }
        let Some((id, delay)) = anchored_topic.zip(delays.next()) else {
            return Err(err("KAFKA_REANCHOR_REQUIRED"));
        };
        let (next_low, next_high) = recheck(id, Duration::from_millis(delay))?;
        if next_high < high || next_low < low {
            return Err(err("KAFKA_REANCHOR_REQUIRED"));
        }
        (low, high) = (next_low, next_high);
    }
}

fn reader_startup_high(
    consumer: &BaseConsumer,
    cursor: &Cursor,
    max_tail: usize,
    anchored_topic: Option<&str>,
    deadline: Instant,
    mut wait: impl FnMut(Duration),
) -> Result<i64> {
    let watermarks = || {
        consumer
            .fetch_watermarks(&cursor.topic, 0, Timeout::After(topic_remaining(deadline)?))
            .map_err(|_| err("KAFKA_WATERMARKS"))
    };
    startup_high(
        cursor.offset,
        max_tail,
        watermarks()?,
        anchored_topic,
        |id, delay| {
            if deadline.saturating_duration_since(Instant::now()) <= delay {
                return Err(err("KAFKA_REANCHOR_REQUIRED"));
            }
            wait(delay);
            topic_identity::verify(
                consumer.client(),
                &cursor.topic,
                id,
                topic_remaining(deadline)?,
            )?;
            watermarks()
        },
    )
}

#[test]
fn startup_high_only_waits_for_a_lagging_bound_committed_end() {
    let mut observations = [(0, 0), (0, 4)].into_iter();
    let high = startup_high(3, 8, (0, 0), Some("bound"), |id, _| {
        assert_eq!(id, "bound");
        Ok(observations.next().unwrap())
    });
    assert_eq!(high.unwrap(), 4);
    assert_eq!(observations.next(), None);
    let never = |_: &str, _: Duration| -> Result<(i64, i64)> { panic!("unexpected recheck") };
    assert_eq!(startup_high(3, 8, (0, 3), Some("bound"), never).unwrap(), 3);
    assert!(startup_high(3, 8, (0, 0), None, never).is_err());
    assert!(startup_high(3, 8, (4, 4), Some("bound"), never).is_err());
    assert!(startup_high(3, 8, (0, 12), Some("bound"), never).is_err());
    for invalid in [(4, 4), (0, 12), (0, 1), (2, 1)] {
        assert!(startup_high(3, 8, (0, 2), Some("bound"), |_, _| Ok(invalid)).is_err());
    }
    let mut total = Duration::ZERO;
    assert!(startup_high(3, 8, (0, 0), Some("bound"), |_, delay| {
        total += delay;
        Ok((0, 0))
    })
    .is_err());
    assert_eq!(total, Duration::from_millis(100));
    for failure in ["KAFKA_TOPIC_ID_CHANGED", "KAFKA_TOPIC_ID_DEADLINE"] {
        let result = startup_high(3, 8, (0, 0), Some("bound"), |_, _| Err(err(failure)));
        assert_eq!(result.unwrap_err().0, failure);
    }
}

#[cfg(all(test, feature = "external-authority-tests"))]
mod startup_tests;

impl Reader {
    /// Only an independently attested cold checkpoint may bridge a lagging
    /// committed end. Resuming a local cursor must not accept replacement
    /// records at the same offsets after truncation on the same topic UUID.
    pub fn open_cold_checkpoint(
        connection: &BrokerConnection,
        group: &str,
        boot: &Bootstrap,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
        expected_topic_id: Option<&str>,
    ) -> Result<Self> {
        if boot.snapshot.reference.journal_seq == 0 || boot.cursor.offset < 1 {
            return Err(err("JOURNAL_CURSOR_INVALID"));
        }
        if let Some(id) = expected_topic_id {
            topic_identity::validate(id)?;
        }
        let deadline = topic_deadline(timeout)?;
        let reader = Self::open_for_fence(
            connection,
            group,
            &boot.cursor,
            ReaderFence::Anchored(boot.snapshot.reference.clone()),
            max_bytes,
            max_tail,
            topic_remaining(deadline)?,
            expected_topic_id,
            true,
        )?;
        reader.attest_checkpoint(
            connection,
            boot,
            max_bytes,
            max_tail,
            topic_remaining(deadline)?,
        )?;
        Ok(reader)
    }

    pub fn attest_checkpoint(
        &self,
        connection: &BrokerConnection,
        boot: &Bootstrap,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
    ) -> Result<()> {
        if self.cursor() != boot.cursor || self.reference() != Some(&boot.snapshot.reference) {
            return Err(err("KAFKA_CHECKPOINT_CURSOR_MISMATCH"));
        }
        let Some(topic_id) = self.topic_id() else {
            // Legacy development brokers never qualify for a watermark wait.
            return Ok(());
        };
        let unit = consumer_checkpoint_at_with_expected_topic_id(
            connection,
            &boot.cursor,
            max_bytes,
            max_tail,
            timeout,
            topic_id,
        )?;
        if unit.snapshot != boot.snapshot
            || !matches!(
                unit.kind.as_str(),
                "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT" | "REORG_COMMIT"
            )
        {
            return Err(err("KAFKA_CHECKPOINT_SNAPSHOT_UNATTESTED"));
        }
        Ok(())
    }

    /// Read a replica's journal from its already qualified snapshot and cursor.
    pub fn open(
        brokers: &[String],
        group: &str,
        cursor: &Cursor,
        reference: &SnapshotRef,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
    ) -> Result<Self> {
        Self::open_with_connection(
            &BrokerConnection::plaintext(brokers),
            group,
            cursor,
            reference,
            max_bytes,
            max_tail,
            timeout,
        )
    }

    pub fn open_with_connection(
        connection: &BrokerConnection,
        group: &str,
        cursor: &Cursor,
        reference: &SnapshotRef,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
    ) -> Result<Self> {
        Self::open_anchored(
            connection, group, cursor, reference, max_bytes, max_tail, timeout, None,
        )
    }

    /// Reopen a replica cursor already bound to a broker-observed topic UUID.
    pub fn open_with_expected_topic_id(
        connection: &BrokerConnection,
        group: &str,
        cursor: &Cursor,
        reference: &SnapshotRef,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
        expected_topic_id: &str,
    ) -> Result<Self> {
        topic_identity::validate(expected_topic_id)?;
        Self::open_anchored(
            connection,
            group,
            cursor,
            reference,
            max_bytes,
            max_tail,
            timeout,
            Some(expected_topic_id),
        )
    }

    fn open_anchored(
        connection: &BrokerConnection,
        group: &str,
        cursor: &Cursor,
        reference: &SnapshotRef,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
        expected_topic_id: Option<&str>,
    ) -> Result<Self> {
        if reference.journal_seq == 0 {
            return Err(err("JOURNAL_CURSOR_INVALID"));
        }
        Self::open_for_fence(
            connection,
            group,
            cursor,
            ReaderFence::Anchored(reference.clone()),
            max_bytes,
            max_tail,
            timeout,
            expected_topic_id,
            false,
        )
    }

    /// Follow the committed journal. The caller validates every returned unit
    /// against its previous complete unit before advancing its durable cursor.
    pub fn open_standby_with_connection(
        connection: &BrokerConnection,
        group: &str,
        cursor: &Cursor,
        reference: &SnapshotRef,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
    ) -> Result<Self> {
        if reference.journal_seq == 0 {
            return Err(err("JOURNAL_CURSOR_INVALID"));
        }
        Self::open_for_fence(
            connection,
            group,
            cursor,
            ReaderFence::Standby(reference.clone()),
            max_bytes,
            max_tail,
            timeout,
            None,
            false,
        )
    }

    /// Inspect the sequence of committed records without qualifying a replica.
    pub fn open_unanchored(
        brokers: &[String],
        group: &str,
        cursor: &Cursor,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
    ) -> Result<Self> {
        Self::open_for_fence(
            &BrokerConnection::plaintext(brokers),
            group,
            cursor,
            ReaderFence::Sequence(0),
            max_bytes,
            max_tail,
            timeout,
            None,
            false,
        )
    }

    fn open_for_fence(
        connection: &BrokerConnection,
        group: &str,
        cursor: &Cursor,
        fence: ReaderFence,
        max_bytes: usize,
        max_tail: usize,
        timeout: Duration,
        expected_topic_id: Option<&str>,
        cold_checkpoint: bool,
    ) -> Result<Self> {
        if cursor.partition != 0 || cursor.offset < 0 {
            return Err(err("JOURNAL_CURSOR_INVALID"));
        }
        let consumer: BaseConsumer = connection
            .client_config()
            .set("group.id", group)
            .set("isolation.level", "read_committed")
            .set("enable.auto.commit", "false")
            .set("enable.auto.offset.store", "false")
            .set("enable.partition.eof", "true")
            .set("auto.offset.reset", "error")
            .set("allow.auto.create.topics", "false")
            .set("fetch.message.max.bytes", max_bytes.to_string())
            .create()
            .map_err(|_| err("KAFKA_CLIENT_CONFIG"))?;
        let deadline = topic_deadline(timeout)?;
        let topic_id = if let Some(expected) = expected_topic_id {
            topic_identity::verify(
                consumer.client(),
                &cursor.topic,
                expected,
                topic_remaining(deadline)?,
            )?;
            Some(expected.to_owned())
        } else {
            observe_topic_id(
                connection,
                &consumer,
                &cursor.topic,
                topic_remaining(deadline)?,
            )?
        };
        if topic_id.is_none() {
            validate_topic(consumer.client(), &cursor.topic, topic_remaining(deadline)?)?;
        }
        let high = reader_startup_high(
            &consumer,
            cursor,
            max_tail,
            topic_id.as_deref().filter(|_| cold_checkpoint),
            deadline,
            std::thread::sleep,
        )?;
        let mut assignment = TopicPartitionList::new();
        assignment
            .add_partition_offset(&cursor.topic, 0, Offset::Offset(cursor.offset))
            .map_err(|_| err("JOURNAL_CURSOR_INVALID"))?;
        consumer
            .assign(&assignment)
            .map_err(|_| err("KAFKA_ASSIGN"))?;
        if let Some(id) = &topic_id {
            topic_identity::verify(
                consumer.client(),
                &cursor.topic,
                id,
                topic_remaining(deadline)?,
            )?;
        }
        Ok(Self {
            consumer,
            topic: cursor.topic.clone(),
            topic_id,
            topic_replaced: AtomicBool::new(false),
            assembler: Assembler::new(max_bytes),
            next_offset: cursor.offset,
            startup_high: high,
            max_tail: max_tail as i64,
            startup_tail: match &fence {
                ReaderFence::Anchored(reference) => Some((ReplayAnchor::Checkpoint, reference.block.timestamp_ms, 0)),
                _ => None,
            },
            fence,
            position: None,
        })
    }
    pub fn poll(&mut self, timeout: Duration) -> Result<Option<Unit>> {
        if self.topic_replaced.load(Ordering::Acquire) {
            return Err(err("KAFKA_TOPIC_ID_CHANGED"));
        }
        let result = self.consumer.poll(timeout);
        let Some(message) = result else {
            return Ok(None);
        };
        let message = match message {
            Ok(m) => m,
            Err(KafkaError::PartitionEOF(_)) => return Ok(None),
            // librdkafka reconnects after this event. The caller still checks
            // broker lag or waits for the startup watermark within its budget.
            Err(error) if reconnecting(&error) => return Ok(None),
            Err(error) => return Err(consumer_error("KAFKA_CONSUME", &error)),
        };
        if message.partition() != 0 || message.topic() != self.topic {
            return Err(err("KAFKA_PARTITION_IDENTITY"));
        }
        let payload = message.payload().ok_or_else(|| err("KAFKA_EMPTY_RECORD"))?;
        let frame = decode_frame(payload)?;
        checkpoint::notice::validate(message.headers(), message.offset(), &frame)?;
        if frame.kind == "BEGIN" {
            self.position = Some(UnitPosition::from_begin(message.offset(), &frame));
        }
        self.next_offset = message
            .offset()
            .checked_add(1)
            .ok_or_else(|| err("JOURNAL_CURSOR_OVERFLOW"))?;
        let unit = self.assembler.push(frame)?;
        if let Some(unit) = &unit {
            self.fence.advance(unit)?;
        }
        // Include BEGIN, every CHUNK and COMMIT. Offsets may also span aborted
        // transactions and control records, which have no delivered payload.
        self.startup_tail = self.startup_tail.and_then(|(anchor, stamp, bytes)| {
            // A complete replacement supersedes the previous anchor and all
            // traffic through its own COMMIT, including its BEGIN and CHUNKs.
            if let Some(unit) = &unit {
                let time = unit.snapshot.reference.block.timestamp_ms;
                match unit.kind.as_str() {
                    "ONLINE_BASELINE_COMMIT" => return Some((ReplayAnchor::Baseline, time, 0)),
                    "REORG_COMMIT" => return Some((ReplayAnchor::Reorg, time, 0)),
                    _ => {}
                }
            }
            bytes.checked_add(payload.len() as u64).map(|sum| (anchor, stamp, sum))
        });
        Ok(unit)
    }
    /// Latest anchor and accepted Kafka payload bytes after it across all
    /// recovery phases. Finish only after verifying the committed boundary.
    pub fn take_startup_tail(&mut self) -> Option<(ReplayAnchor, u64, u64)> {
        self.startup_tail.take()
    }
    pub fn reference(&self) -> Option<&SnapshotRef> {
        match &self.fence {
            ReaderFence::Anchored(reference) | ReaderFence::Standby(reference) => Some(reference),
            ReaderFence::Sequence(_) => None,
        }
    }
    pub fn cursor(&self) -> Cursor {
        Cursor {
            topic: self.topic.clone(),
            partition: 0,
            offset: self.next_offset,
        }
    }
    /// Physical journal UUID bound on this same read-committed consumer.
    pub fn topic_id(&self) -> Option<&str> {
        self.topic_id.as_deref()
    }

    /// Recheck a bound journal on the native consumer. Callers must verify the
    /// UUID after a buffered poll batch before publishing its returned units.
    pub fn verify_topic_id(&self, timeout: Duration) -> Result<()> {
        if self.topic_replaced.load(Ordering::Acquire) {
            return Err(err("KAFKA_TOPIC_ID_CHANGED"));
        }
        if let Some(expected) = self.topic_id() {
            if let Err(error) =
                topic_identity::verify(self.consumer.client(), &self.topic, expected, timeout)
            {
                if error.0 == "KAFKA_TOPIC_ID_CHANGED" {
                    self.topic_replaced.store(true, Ordering::Release);
                }
                return Err(error);
            }
        }
        Ok(())
    }
    /// Position of a unit just returned by `poll`.
    pub fn unit_position(&self) -> Option<&UnitPosition> {
        self.position
            .as_ref()
            .filter(|_| !self.assembler.in_progress())
    }
    pub fn at_committed_boundary(&self) -> bool {
        !self.assembler.in_progress()
    }
    /// The application cursor advances on journal frames only. Kafka's
    /// position also includes transaction control records and aborted batches.
    pub fn reached_startup_watermark(&self) -> Result<bool> {
        if self.next_offset >= self.startup_high {
            return Ok(true);
        }
        let position = self
            .consumer
            .position()
            .map_err(|_| err("KAFKA_POSITION"))?;
        Ok(position
            .find_partition(&self.topic, 0)
            .is_some_and(|p| matches!(p.offset(), Offset::Offset(n) if n >= self.startup_high)))
    }
    pub fn check_lag(&self, timeout: Duration) -> Result<()> {
        let deadline = topic_deadline(timeout)?;
        self.verify_topic_id(topic_remaining(deadline)?)?;
        let (low, high) = self
            .consumer
            .fetch_watermarks(&self.topic, 0, Timeout::After(topic_remaining(deadline)?))
            .map_err(|_| err("KAFKA_WATERMARKS"))?;
        if self.next_offset < low
            || self.next_offset > high
            || high - self.next_offset > self.max_tail
        {
            return Err(err("KAFKA_REANCHOR_REQUIRED"));
        }
        Ok(())
    }
}

fn topic_deadline(timeout: Duration) -> Result<Instant> {
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| err("KAFKA_TOPIC_ID_DEADLINE"))
}

fn topic_remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|time| !time.is_zero())
        .ok_or_else(|| err("KAFKA_TOPIC_ID_DEADLINE"))
}

fn observe_topic_id(
    connection: &BrokerConnection,
    consumer: &BaseConsumer,
    topic: &str,
    timeout: Duration,
) -> Result<Option<String>> {
    match topic_identity::describe(consumer.client(), topic, timeout) {
        Ok(topic_id) => Ok(Some(topic_id)),
        Err(error)
            if !connection.requires_topic_id() && error.0 == "KAFKA_TOPIC_ID_UNAVAILABLE" =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Read native identity without joining a group, assigning a partition, or writing offsets.
pub fn consumer_topic_id(
    connection: &BrokerConnection,
    topic: &str,
    timeout: Duration,
) -> Result<Option<String>> {
    let consumer: BaseConsumer = connection
        .client_config()
        .set("group.id", "quote.topic-identity")
        .set("enable.auto.commit", "false")
        .set("enable.auto.offset.store", "false")
        .set("allow.auto.create.topics", "false")
        .create()
        .map_err(|_| err("KAFKA_CLIENT_CONFIG"))?;
    observe_topic_id(connection, &consumer, topic, timeout)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TailPolicy<'a> {
    Owner,
    Consumer,
    Standby(&'a str),
}

fn reconnecting(error: &KafkaError) -> bool {
    matches!(
        error,
        KafkaError::MessageConsumption(
            RDKafkaErrorCode::BrokerTransportFailure | RDKafkaErrorCode::AllBrokersDown
        )
    )
}

fn consumer_error(code: &str, error: &KafkaError) -> xone_domain::Error {
    match error.rdkafka_error_code() {
        Some(reason) => err(&format!("{code}:{reason:?}")),
        None => err(code),
    }
}

pub fn tail(
    brokers: &[String],
    topic: &str,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
) -> Result<(Option<Unit>, Cursor)> {
    let TailRead { unit, cursor, .. } = read_tail(
        &BrokerConnection::plaintext(brokers),
        topic,
        max_bytes,
        max_records,
        timeout,
        TailBounds::Full,
        TailPolicy::Owner,
        |_, _, _| Ok(()),
    )?;
    Ok((unit, cursor))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitPosition {
    pub begin_offset: i64,
    pub payload_sha256: String,
}

impl UnitPosition {
    fn from_begin(begin_offset: i64, frame: &Frame) -> Self {
        Self {
            begin_offset,
            payload_sha256: frame.payload_sha256.clone(),
        }
    }
}

pub struct TailMatch {
    pub unit: Unit,
    pub cursor: Cursor,
    pub position: Option<UnitPosition>,
}

/// Read the bounded committed tail using the standby's read-only consumer
/// identity. An exact anchor, when supplied, must end at that unit's cursor.
pub fn standby_checkpoint_with_connection(
    connection: &BrokerConnection,
    group: &str,
    topic: &str,
    exact: Option<&Cursor>,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
) -> Result<Option<TailMatch>> {
    if exact
        .is_some_and(|cursor| cursor.topic != topic || cursor.partition != 0 || cursor.offset < 1)
    {
        return Err(err("JOURNAL_CURSOR_INVALID"));
    }
    let TailRead {
        unit,
        cursor,
        position,
        ..
    } = read_tail(
        connection,
        topic,
        max_bytes,
        max_records,
        timeout,
        exact.map_or(TailBounds::Full, |cursor| TailBounds::Exact(cursor.offset)),
        TailPolicy::Standby(group),
        |_, _, _| Ok(()),
    )?;
    if exact.is_some_and(|expected| *expected != cursor) {
        return Err(err("KAFKA_CHECKPOINT_CURSOR_MISMATCH"));
    }
    Ok(unit.map(|unit| TailMatch {
        unit,
        cursor,
        position,
    }))
}

pub fn validate_standby_transition(previous: &Unit, next: &Unit) -> Result<()> {
    validate_tail_transition(previous, next, TailPolicy::Owner)
}

/// Scan the normal bounded committed tail and retain the unit ending at the
/// requested sequence, even if a newer complete unit establishes the floor.
pub fn tail_with_sequence(
    brokers: &[String],
    topic: &str,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    sequence: Option<u64>,
) -> Result<(Option<Unit>, Option<TailMatch>)> {
    tail_with_connection(
        &BrokerConnection::plaintext(brokers),
        topic,
        max_bytes,
        max_records,
        timeout,
        sequence,
    )
}

pub fn tail_with_connection(
    connection: &BrokerConnection,
    topic: &str,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    sequence: Option<u64>,
) -> Result<(Option<Unit>, Option<TailMatch>)> {
    let (latest, matched) = owner_replay_tail_with_connection(
        connection,
        topic,
        max_bytes,
        max_records,
        timeout,
        sequence,
    )?;
    Ok((latest.map(|row| row.unit), matched))
}

pub fn owner_replay_tail_with_connection(
    connection: &BrokerConnection,
    topic: &str,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    sequence: Option<u64>,
) -> Result<(Option<TailMatch>, Option<TailMatch>)> {
    let replay = owner_replay_tail_with_metadata(
        connection,
        topic,
        max_bytes,
        max_records,
        timeout,
        sequence,
    )?;
    Ok((replay.latest, replay.matched))
}

pub struct OwnerTailReplay {
    pub latest: Option<TailMatch>,
    pub matched: Option<TailMatch>,
    /// Both partition watermarks coincide above the origin. Earlier commits
    /// may have existed even though there are no retained records now.
    pub fully_clipped: bool,
}

pub fn owner_replay_tail_with_metadata(
    connection: &BrokerConnection,
    topic: &str,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    sequence: Option<u64>,
) -> Result<OwnerTailReplay> {
    owner_replay_tail_with_topic_id(
        connection,
        topic,
        max_bytes,
        max_records,
        timeout,
        sequence,
        None,
    )
}

pub fn owner_replay_tail_with_topic_id(
    connection: &BrokerConnection,
    topic: &str,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    sequence: Option<u64>,
    expected_topic_id: Option<&str>,
) -> Result<OwnerTailReplay> {
    let mut matched: Option<TailMatch> = None;
    let TailRead {
        unit,
        cursor,
        position,
        fully_clipped,
    } = read_tail(
        connection,
        topic,
        max_bytes,
        max_records,
        timeout,
        expected_topic_id.map_or(TailBounds::Full, TailBounds::TopicId),
        TailPolicy::Owner,
        |unit, cursor, position| {
            if Some(unit.snapshot.reference.journal_seq) == sequence {
                matched = Some(TailMatch {
                    unit: unit.clone(),
                    cursor: cursor.clone(),
                    position: Some(position.clone()),
                });
            }
            Ok(())
        },
    )?;
    Ok(OwnerTailReplay {
        latest: unit.map(|unit| TailMatch {
            unit,
            cursor,
            position,
        }),
        matched,
        fully_clipped,
    })
}

/// Verify a standby's exact first transaction, then replay through the
/// post-fence watermark with the standard owner transition rules.
pub fn owner_replay_from_anchor(
    connection: &BrokerConnection,
    topic: &str,
    anchor: &TailMatch,
    max_bytes: usize,
    max_records: usize,
    deadline: std::time::Instant,
) -> Result<TailMatch> {
    owner_replay_from_anchor_with_topic_id(
        connection,
        topic,
        anchor,
        max_bytes,
        max_records,
        deadline,
        None,
    )
}

pub fn owner_replay_from_anchor_with_topic_id(
    connection: &BrokerConnection,
    topic: &str,
    anchor: &TailMatch,
    max_bytes: usize,
    max_records: usize,
    deadline: std::time::Instant,
    expected_topic_id: Option<&str>,
) -> Result<TailMatch> {
    let TailRead {
        unit,
        cursor,
        position,
        ..
    } = read_tail(
        connection,
        topic,
        max_bytes,
        max_records,
        Duration::ZERO,
        TailBounds::Warm {
            anchor,
            deadline,
            expected_topic_id,
        },
        TailPolicy::Owner,
        |_, _, _| Ok(()),
    )?;
    Ok(TailMatch {
        unit: unit.ok_or_else(|| err("KAFKA_WARM_ANCHOR_MISSING"))?,
        cursor,
        position,
    })
}

/// Read the complete, retained transaction unit ending at an application cursor.
pub fn checkpoint_at(
    brokers: &[String],
    cursor: &Cursor,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
) -> Result<Unit> {
    checkpoint_at_with_policy(
        &BrokerConnection::plaintext(brokers),
        cursor,
        max_bytes,
        max_records,
        timeout,
        TailPolicy::Owner,
        None,
    )
}

/// Read the retained unit at a replica's cursor. The replica validates full
/// snapshot transitions separately when it applies journal units.
pub fn consumer_checkpoint_at(
    brokers: &[String],
    cursor: &Cursor,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
) -> Result<Unit> {
    consumer_checkpoint_at_with_connection(
        &BrokerConnection::plaintext(brokers),
        cursor,
        max_bytes,
        max_records,
        timeout,
    )
}

pub fn consumer_checkpoint_at_with_connection(
    connection: &BrokerConnection,
    cursor: &Cursor,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
) -> Result<Unit> {
    checkpoint_at_with_policy(
        connection,
        cursor,
        max_bytes,
        max_records,
        timeout,
        TailPolicy::Consumer,
        None,
    )
}

/// Verify the retained transaction on the same physical topic seen before and after the scan.
pub fn consumer_checkpoint_at_with_expected_topic_id(
    connection: &BrokerConnection,
    cursor: &Cursor,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    expected_topic_id: &str,
) -> Result<Unit> {
    topic_identity::validate(expected_topic_id)?;
    checkpoint_at_with_policy(
        connection,
        cursor,
        max_bytes,
        max_records,
        timeout,
        TailPolicy::Consumer,
        Some(expected_topic_id),
    )
}

fn checkpoint_at_with_policy(
    connection: &BrokerConnection,
    cursor: &Cursor,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    policy: TailPolicy<'_>,
    expected_topic_id: Option<&str>,
) -> Result<Unit> {
    if cursor.partition != 0 || cursor.offset < 1 {
        return Err(err("JOURNAL_CURSOR_INVALID"));
    }
    let TailRead {
        unit,
        cursor: actual,
        ..
    } = read_tail(
        connection,
        &cursor.topic,
        max_bytes,
        max_records,
        timeout,
        match expected_topic_id {
            Some(topic_id) => TailBounds::ExactTopic {
                offset: cursor.offset,
                topic_id,
            },
            None => TailBounds::Exact(cursor.offset),
        },
        policy,
        |_, _, _| Ok(()),
    )?;
    if actual != *cursor {
        return Err(err("KAFKA_CHECKPOINT_CURSOR_MISMATCH"));
    }
    unit.ok_or_else(|| err("KAFKA_TAIL_BASELINE_NOT_FOUND"))
}

enum TailBounds<'a> {
    Full,
    TopicId(&'a str),
    Exact(i64),
    ExactTopic {
        offset: i64,
        topic_id: &'a str,
    },
    Warm {
        anchor: &'a TailMatch,
        deadline: std::time::Instant,
        expected_topic_id: Option<&'a str>,
    },
}

fn tail_remaining(deadline: Option<std::time::Instant>, timeout: Duration) -> Result<Duration> {
    let remaining = deadline.map_or(timeout, |end| {
        end.saturating_duration_since(std::time::Instant::now())
    });
    if remaining.is_zero() {
        return Err(err("KAFKA_TAIL_DEADLINE"));
    }
    Ok(remaining)
}

fn warm_start(anchor: &TailMatch, topic: &str, full_start: i64, high: i64) -> Result<i64> {
    let position = anchor
        .position
        .as_ref()
        .ok_or_else(|| err("KAFKA_WARM_ANCHOR_MISSING"))?;
    if anchor.cursor.topic != topic
        || anchor.cursor.partition != 0
        || position.begin_offset <= full_start
        || position.begin_offset >= anchor.cursor.offset
        || anchor.cursor.offset > high
    {
        return Err(err("KAFKA_WARM_ANCHOR_RANGE"));
    }
    Ok(position.begin_offset)
}

fn check_warm_unit(
    anchor: &TailMatch,
    actual: &Unit,
    cursor: &Cursor,
    position: &UnitPosition,
) -> Result<()> {
    if anchor.cursor != *cursor
        || anchor.position.as_ref() != Some(position)
        || encode_unit(&anchor.unit)? != encode_unit(actual)?
    {
        return Err(err("KAFKA_WARM_ANCHOR_CONFLICT"));
    }
    Ok(())
}

#[test]
fn warm_tail_requires_a_shorter_scan_and_exact_physical_unit() {
    let mut anchor = TailMatch {
        unit: Unit {
            snapshot: serde_json::from_str(include_str!(
                "../../../test/fixtures/evm/baseline.json"
            ))
            .unwrap(),
            normalized_facts: None,
            kind: "ONLINE_BASELINE_COMMIT".to_owned(),
        },
        cursor: Cursor {
            topic: "journal".to_owned(),
            partition: 0,
            offset: 23,
        },
        position: Some(UnitPosition {
            begin_offset: 20,
            payload_sha256: "a".repeat(64),
        }),
    };
    assert_eq!(warm_start(&anchor, "journal", 2, 25).unwrap(), 20);
    assert!(warm_start(&anchor, "journal", 20, 25).is_err());
    assert!(warm_start(&anchor, "journal", 2, 22).is_err());
    assert!(warm_start(&anchor, "new-topic", 2, 25).is_err());
    let position = anchor.position.clone().unwrap();
    check_warm_unit(&anchor, &anchor.unit, &anchor.cursor, &position).unwrap();
    let mut cursor = anchor.cursor.clone();
    cursor.offset += 1;
    assert!(check_warm_unit(&anchor, &anchor.unit, &cursor, &position).is_err());
    let mut different_hash = position.clone();
    different_hash.payload_sha256 = "b".repeat(64);
    assert!(check_warm_unit(&anchor, &anchor.unit, &anchor.cursor, &different_hash).is_err());
    let mut different_unit = anchor.unit.clone();
    different_unit.kind = "ONLINE_SCOPE_REVOKED".to_owned();
    assert!(check_warm_unit(&anchor, &different_unit, &anchor.cursor, &position).is_err());
    anchor.position = None;
    assert!(warm_start(&anchor, "journal", 2, 25).is_err());
}

struct TailRead {
    unit: Option<Unit>,
    cursor: Cursor,
    position: Option<UnitPosition>,
    fully_clipped: bool,
}

fn tail_consumer_config(
    connection: &BrokerConnection,
    group: &str,
    warm: bool,
) -> rdkafka::ClientConfig {
    let mut config = connection.client_config();
    config
        .set("group.id", group)
        .set("isolation.level", "read_committed")
        .set("enable.auto.commit", "false")
        .set("enable.auto.offset.store", "false")
        .set("enable.partition.eof", "true")
        .set("auto.offset.reset", "error")
        .set("allow.auto.create.topics", "false");
    if warm {
        // An outstanding long poll can queue the post-scan DescribeTopics
        // behind another fetch. Leave room for both inside the warm deadline.
        config.set("fetch.wait.max.ms", "50");
    }
    config
}

#[test]
fn warm_tail_bounds_long_poll_without_changing_full_replay() {
    let connection = BrokerConnection::plaintext(&["localhost:9092".into()]);
    for warm in [true, false] {
        let config = tail_consumer_config(&connection, "xone-owner-bootstrap-tail", warm);
        assert_eq!(config.get("fetch.wait.max.ms"), warm.then_some("50"));
        assert_eq!(config.get("isolation.level"), Some("read_committed"));
        assert_eq!(config.get("enable.partition.eof"), Some("true"));
        assert_eq!(config.get("enable.auto.commit"), Some("false"));
    }
}

fn read_tail(
    connection: &BrokerConnection,
    topic: &str,
    max_bytes: usize,
    max_records: usize,
    timeout: Duration,
    bounds: TailBounds<'_>,
    policy: TailPolicy<'_>,
    mut observe: impl FnMut(&Unit, &Cursor, &UnitPosition) -> Result<()>,
) -> Result<TailRead> {
    let (checkpoint_offset, warm, deadline, expected_topic_id) = match bounds {
        TailBounds::Full => (None, None, None, None),
        TailBounds::TopicId(topic_id) => {
            (None, None, Some(topic_deadline(timeout)?), Some(topic_id))
        }
        TailBounds::Exact(offset) => (Some(offset), None, None, None),
        TailBounds::ExactTopic { offset, topic_id } => (
            Some(offset),
            None,
            Some(topic_deadline(timeout)?),
            Some(topic_id),
        ),
        TailBounds::Warm {
            anchor,
            deadline,
            expected_topic_id,
        } => (None, Some(anchor), Some(deadline), expected_topic_id),
    };
    let exact_topic_checkpoint = checkpoint_offset.is_some() && expected_topic_id.is_some();
    let group = match policy {
        TailPolicy::Owner => "xone-owner-bootstrap-tail",
        TailPolicy::Consumer => "quote.peer-checkpoint",
        TailPolicy::Standby(group) => group,
    };
    let consumer: BaseConsumer = tail_consumer_config(connection, group, warm.is_some())
        .create()
        .map_err(|_| err("KAFKA_CLIENT_CONFIG"))?;
    let verify_topic_id = || {
        if let Some(expected) = expected_topic_id {
            topic_identity::verify(
                consumer.client(),
                topic,
                expected,
                tail_remaining(deadline, timeout)?,
            )?;
        }
        Ok(())
    };
    if expected_topic_id.is_some() {
        verify_topic_id()?;
    } else {
        validate_topic(consumer.client(), topic, tail_remaining(deadline, timeout)?)?;
    }
    let (low, high) = consumer
        .fetch_watermarks(topic, 0, Timeout::After(tail_remaining(deadline, timeout)?))
        .map_err(|_| err("KAFKA_WATERMARKS"))?;
    let full_start = low.max(high - max_records as i64);
    let start = warm.map_or(Ok(full_start), |anchor| {
        warm_start(anchor, topic, full_start, high)
    })?;
    let end = checkpoint_offset.unwrap_or(high);
    if checkpoint_offset.is_some() && (end <= start || end > high) {
        return Err(err("KAFKA_REANCHOR_REQUIRED"));
    }
    let mut list = TopicPartitionList::new();
    list.add_partition_offset(topic, 0, Offset::Offset(start))
        .map_err(|_| err("JOURNAL_CURSOR_INVALID"))?;
    consumer.assign(&list).map_err(|_| err("KAFKA_ASSIGN"))?;
    let deadline = deadline.unwrap_or_else(|| std::time::Instant::now() + timeout);
    let mut assembler = Assembler::new(max_bytes);
    let mut latest = None;
    let mut latest_position = None;
    let mut begin_position = None;
    let mut saw_committed_record = false;
    let mut cursor = Cursor {
        topic: topic.into(),
        partition: 0,
        offset: high,
    };
    if low == high {
        verify_topic_id()?;
        return Ok(TailRead {
            unit: None,
            cursor,
            position: None,
            fully_clipped: low > 0,
        });
    }
    loop {
        let wait = tail_remaining(Some(deadline), timeout)?.min(Duration::from_millis(100));
        match consumer.poll(wait) {
            None => {}
            Some(Err(KafkaError::PartitionEOF(_))) => {
                let position = consumer.position().map_err(|_| err("KAFKA_POSITION"))?;
                if position
                    .find_partition(topic, 0)
                    .is_some_and(|p| matches!(p.offset(),Offset::Offset(n) if n>=end))
                {
                    break;
                }
            }
            Some(Err(error)) if reconnecting(&error) => {}
            Some(Err(error)) => return Err(consumer_error("KAFKA_TAIL_FETCH", &error)),
            Some(Ok(m)) => {
                if m.partition() != 0 || m.topic() != topic {
                    return Err(err("KAFKA_PARTITION_IDENTITY"));
                }
                if m.offset() >= end {
                    break;
                }
                saw_committed_record = true;
                let f = decode_frame(m.payload().ok_or_else(|| err("KAFKA_EMPTY_RECORD"))?)?;
                checkpoint::notice::validate(m.headers(), m.offset(), &f)?;
                if let Some(anchor) = warm.filter(|_| latest.is_none() && !assembler.in_progress())
                {
                    let r = &anchor.unit.snapshot.reference;
                    let id = format!(
                        "{}/{}/{}/{}",
                        r.block.chain_key,
                        r.owner_assignment_version,
                        r.writer_epoch,
                        r.journal_seq
                    );
                    if m.offset() != start
                        || f.kind != "BEGIN"
                        || f.unit_id != id
                        || f.reference != *r
                        || f.payload_sha256
                            != anchor
                                .position
                                .as_ref()
                                .expect("checked position")
                                .payload_sha256
                    {
                        return Err(err("KAFKA_WARM_ANCHOR_CONFLICT"));
                    }
                }
                if !assembler.in_progress() && f.kind != "BEGIN" && latest.is_none() && start != 0 {
                    continue;
                }
                if f.kind == "BEGIN" {
                    // An exact checkpoint can follow a truncated frame prefix
                    // bypassed by HEAD_FIRST. Full and warm replay still
                    // validate every transition and reject interleaved units.
                    if exact_topic_checkpoint {
                        assembler.reset();
                    }
                    begin_position = Some(UnitPosition::from_begin(m.offset(), &f));
                }
                if let Some(u) = assembler.push(f)? {
                    let position = begin_position
                        .take()
                        .ok_or_else(|| err("JOURNAL_BEGIN_REQUIRED"))?;
                    cursor.offset = m
                        .offset()
                        .checked_add(1)
                        .ok_or_else(|| err("JOURNAL_CURSOR_OVERFLOW"))?;
                    if let Some(previous) = latest.as_ref().filter(|_| !exact_topic_checkpoint) {
                        validate_tail_transition(previous, &u, policy)?;
                    } else if let Some(anchor) = warm {
                        check_warm_unit(anchor, &u, &cursor, &position)?;
                    }
                    observe(&u, &cursor, &position)?;
                    latest_position = Some(position);
                    latest = Some(u);
                    if checkpoint_offset == Some(cursor.offset) {
                        break;
                    }
                }
            }
        }
    }
    if assembler.in_progress() {
        return Err(err("KAFKA_INCOMPLETE_TRANSACTION_UNIT"));
    }
    // A fenced initial transaction can leave only aborted/control offsets.
    // Require the full prefix and no visible frames before treating it as empty.
    if latest.is_none() && (checkpoint_offset.is_some() || start != 0 || saw_committed_record) {
        return Err(err("KAFKA_TAIL_BASELINE_NOT_FOUND"));
    }
    verify_topic_id()?;
    Ok(TailRead {
        unit: latest,
        cursor,
        position: latest_position,
        fully_clipped: false,
    })
}

fn validate_owner(old: &SnapshotRef, new: &SnapshotRef) -> Result<()> {
    if new.block.chain_key != old.block.chain_key
        || new.owner_assignment_version < old.owner_assignment_version
        || new.owner_assignment_version == old.owner_assignment_version
            && new.owner_service != old.owner_service
    {
        return Err(err("JOURNAL_OWNER_MISMATCH"));
    }
    Ok(())
}

fn validate_transition(old: &SnapshotRef, next: &Unit) -> Result<()> {
    let new = &next.snapshot.reference;
    validate_owner(old, new)?;
    if new.journal_seq <= old.journal_seq
        || new.writer_epoch < old.writer_epoch
        || new.canonical_epoch < old.canonical_epoch
    {
        return Err(err("KAFKA_TAIL_FENCE_REGRESSION"));
    }
    // A new baseline can cross a lost journal range. Following records
    // must remain contiguous within that generation.
    if next.kind == "ONLINE_BASELINE_COMMIT" {
        if new.online_generation <= old.online_generation {
            return Err(err("KAFKA_TAIL_GENERATION_MISMATCH"));
        }
        return Ok(());
    }
    if new.online_generation != old.online_generation
        || new.owner_assignment_version != old.owner_assignment_version
    {
        return Err(err("KAFKA_TAIL_GENERATION_MISMATCH"));
    }
    if new.journal_seq - old.journal_seq != 1 {
        return Err(err("JOURNAL_SEQUENCE_GAP"));
    }
    Ok(())
}

fn validate_tail_transition(previous: &Unit, next: &Unit, policy: TailPolicy<'_>) -> Result<()> {
    let old = &previous.snapshot.reference;
    let new = &next.snapshot.reference;
    if new.journal_seq == old.journal_seq {
        if policy != TailPolicy::Consumer {
            validate_owner(old, new)?;
        }
        if encode_unit(previous)? != encode_unit(next)? {
            return Err(err("KAFKA_TAIL_SEQUENCE_CONFLICT"));
        }
        return Ok(());
    }
    validate_transition(old, next)?;
    if policy == TailPolicy::Consumer || next.kind == "ONLINE_BASELINE_COMMIT" {
        return Ok(());
    }
    if next.kind == "REORG_BEGIN" {
        if new.canonical_epoch - old.canonical_epoch != 1 || previous.kind == "REORG_BEGIN" {
            return Err(err("KAFKA_TAIL_REORG_TRANSITION"));
        }
    } else if new.canonical_epoch != old.canonical_epoch
        || (next.kind == "REORG_COMMIT") != (previous.kind == "REORG_BEGIN")
        || previous.kind == "ONLINE_SCOPE_REVOKED"
    {
        return Err(err("KAFKA_TAIL_REORG_TRANSITION"));
    }
    Ok(())
}

#[test]
fn committed_tail_enforces_sequence_and_reorg_boundaries() {
    let verify =
        |previous: &Unit, next: &Unit| validate_tail_transition(previous, next, TailPolicy::Owner);
    let first = Unit {
        snapshot: serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap(),
        normalized_facts: None,
        kind: "ONLINE_BASELINE_COMMIT".into(),
    };
    assert!(verify(&first, &first).is_ok());
    let mut block = first.clone();
    block.kind = "BLOCK_COMMIT".into();
    assert_eq!(
        verify(&first, &block).unwrap_err().0,
        "KAFKA_TAIL_SEQUENCE_CONFLICT"
    );
    block.snapshot.reference.journal_seq += 1;
    assert!(verify(&first, &block).is_ok());
    block.snapshot.reference.journal_seq += 1;
    assert_eq!(
        verify(&first, &block).unwrap_err().0,
        "JOURNAL_SEQUENCE_GAP"
    );
    block.kind = "ONLINE_BASELINE_COMMIT".into();
    block.snapshot.reference.online_generation += 1;
    assert!(verify(&first, &block).is_ok());
    block.snapshot.reference.writer_epoch -= 1;
    assert_eq!(
        verify(&first, &block).unwrap_err().0,
        "KAFKA_TAIL_FENCE_REGRESSION"
    );

    let mut begin = first.clone();
    begin.kind = "REORG_BEGIN".into();
    begin.snapshot.reference.journal_seq += 1;
    begin.snapshot.reference.canonical_epoch += 1;
    assert!(verify(&first, &begin).is_ok());
    let mut commit = begin.clone();
    commit.kind = "REORG_COMMIT".into();
    commit.snapshot.reference.journal_seq += 1;
    assert!(verify(&begin, &commit).is_ok());
    commit.snapshot.reference.journal_seq -= 1;
    assert_eq!(
        verify(&first, &commit).unwrap_err().0,
        "KAFKA_TAIL_REORG_TRANSITION"
    );
    assert!(validate_tail_transition(&first, &commit, TailPolicy::Consumer).is_ok());
}

#[test]
fn anchored_reader_only_bridges_gaps_with_forward_baselines() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut fence = ReaderFence::Anchored(snapshot.reference.clone());
    let mut next = Unit {
        snapshot,
        kind: "BLOCK_COMMIT".into(),
        normalized_facts: None,
    };
    next.snapshot.reference.journal_seq += 1;
    assert!(fence.advance(&next).is_ok());
    next.snapshot.reference.journal_seq += 3;
    assert_eq!(fence.advance(&next).unwrap_err().0, "JOURNAL_SEQUENCE_GAP");
    next.kind = "ONLINE_BASELINE_COMMIT".into();
    assert_eq!(
        fence.advance(&next).unwrap_err().0,
        "KAFKA_TAIL_GENERATION_MISMATCH"
    );
    next.snapshot.reference.online_generation += 1;
    assert!(fence.advance(&next).is_ok());
    next.snapshot.reference.journal_seq += 1;
    next.snapshot.reference.online_generation += 1;
    next.snapshot.reference.writer_epoch -= 1;
    assert_eq!(
        fence.advance(&next).unwrap_err().0,
        "KAFKA_TAIL_FENCE_REGRESSION"
    );
    next.snapshot.reference.block.chain_key = "evm:1".into();
    assert_eq!(
        fence.advance(&next).unwrap_err().0,
        "JOURNAL_OWNER_MISMATCH"
    );
}

pub fn encode_unit(u: &Unit) -> Result<Vec<u8>> {
    if let Some(f) = &u.normalized_facts {
        f.validate(&u.kind, &u.snapshot)?;
    }
    Ok(wire::JournalUnit {
        normalized_facts: u
            .normalized_facts
            .as_ref()
            .map(|f| f.to_proto())
            .transpose()?,
        kind: u.kind.clone(),
        snapshot: Some(wc::snapshot_to_proto(&u.snapshot)?),
    }
    .encode_to_vec())
}

fn check_payload_lengths(journal: usize, bootstrap: usize, max_bytes: usize) -> Result<()> {
    let limit = max_bytes.min(64 << 20);
    if journal > limit || bootstrap > limit {
        return Err(err("JOURNAL_UNIT_LIMIT"));
    }
    Ok(())
}

fn capacity_cursor(topic: &str) -> Result<wire::JournalCursor> {
    cursor_to_proto(&Cursor {
        topic: topic.to_owned(),
        partition: 0,
        offset: i64::MAX,
    })
}

fn check_snapshot_capacity(
    snapshot: wire::OnlineSnapshot,
    kind: &str,
    cursor: &wire::JournalCursor,
    max_bytes: usize,
) -> Result<wire::OnlineSnapshot> {
    let mut journal = wire::JournalUnit {
        kind: kind.into(),
        snapshot: Some(snapshot),
        normalized_facts: None,
    };
    let journal_len = journal.encoded_len();
    let bootstrap = wire::OwnerBootstrap {
        snapshot: journal.snapshot.take(),
        cursor: Some(cursor.clone()),
    };
    check_payload_lengths(journal_len, bootstrap.encoded_len(), max_bytes)?;
    bootstrap.snapshot.ok_or_else(|| err("WIRE_SNAPSHOT_REQUIRED"))
}

/// Check a stamped owner baseline and the exact next-sequence revocation
/// before reserving authority. Both can be served as a complete bootstrap.
pub fn check_baseline_capacity(snapshot: &Snapshot, topic: &str, max_bytes: usize) -> Result<()> {
    check_owner_capacity(snapshot, "ONLINE_BASELINE_COMMIT", topic, max_bytes)
}

/// A block can also become the predecessor of an immediate revocation.
pub fn check_block_capacity(snapshot: &Snapshot, topic: &str, max_bytes: usize) -> Result<()> {
    check_owner_capacity(snapshot, "BLOCK_COMMIT", topic, max_bytes)
}

fn check_owner_capacity(snapshot: &Snapshot, kind: &str, topic: &str, max_bytes: usize) -> Result<()> {
    let cursor = capacity_cursor(topic)?;
    let wire_snapshot = wc::snapshot_to_proto(snapshot)?;
    let mut revoked = check_snapshot_capacity(wire_snapshot, kind, &cursor, max_bytes)?;
    let reference = revoked
        .reference
        .as_mut()
        .ok_or_else(|| err("WIRE_REFERENCE_REQUIRED"))?;
    reference.journal_seq = reference
        .journal_seq
        .checked_add(1)
        .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
    check_snapshot_capacity(revoked, "ONLINE_SCOPE_REVOKED", &cursor, max_bytes)?;
    Ok(())
}

#[test]
fn baseline_capacity_reserves_revocation_bootstrap_at_varint_boundary() {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.journal_seq = 127;
    let cursor = Cursor {
        topic: "canonical.solana-localnet.scope-budget".into(),
        partition: 0,
        offset: i64::MAX,
    };
    let baseline = encode_unit(&Unit {
        kind: "ONLINE_BASELINE_COMMIT".into(),
        snapshot: snapshot.clone(),
        normalized_facts: None,
    })
    .unwrap();
    let bootstrap = encode_bootstrap(&Bootstrap {
        snapshot: snapshot.clone(),
        cursor: cursor.clone(),
    })
    .unwrap();
    let mut revoked = snapshot.clone();
    revoked.reference.journal_seq += 1;
    let revoked_unit = encode_unit(&Unit {
        kind: "ONLINE_SCOPE_REVOKED".into(),
        snapshot: revoked.clone(),
        normalized_facts: None,
    })
    .unwrap();
    let revoked_bootstrap = encode_bootstrap(&Bootstrap {
        snapshot: revoked,
        cursor: cursor.clone(),
    })
    .unwrap();
    assert!(baseline.len() <= bootstrap.len());
    assert!(revoked_unit.len() <= bootstrap.len());
    assert!(bootstrap.len() < revoked_bootstrap.len());
    assert_eq!(
        check_baseline_capacity(&snapshot, &cursor.topic, bootstrap.len()).unwrap_err().0,
        "JOURNAL_UNIT_LIMIT"
    );
    check_baseline_capacity(&snapshot, &cursor.topic, revoked_bootstrap.len()).unwrap();
}

pub fn decode_unit(raw: &[u8]) -> Result<Unit> {
    if raw.len() > 64 << 20 {
        return Err(err("JOURNAL_UNIT_LIMIT"));
    }
    let u = wire::JournalUnit::decode(raw).map_err(|_| err("JOURNAL_PROTOBUF_INVALID"))?;
    let unit = Unit {
        normalized_facts: u
            .normalized_facts
            .map(xone_domain::facts::FactBatch::from_proto)
            .transpose()?,
        kind: u.kind,
        snapshot: wc::snapshot_from_proto(
            u.snapshot.ok_or_else(|| err("WIRE_SNAPSHOT_REQUIRED"))?,
        )?,
    };
    if let Some(f) = &unit.normalized_facts {
        f.validate(&unit.kind, &unit.snapshot)?;
    }
    Ok(unit)
}
pub fn encode_frame(f: &Frame) -> Result<Vec<u8>> {
    let hash = hex::decode(&f.payload_sha256).map_err(|_| err("JOURNAL_PAYLOAD_CHECKSUM"))?;
    if hash.len() != 32 {
        return Err(err("JOURNAL_PAYLOAD_CHECKSUM"));
    }
    Ok(wire::JournalFrame {
        schema_version: f.schema_version,
        unit_id: f.unit_id.clone(),
        kind: f.kind.clone(),
        reference: Some(wc::ref_to_proto(&f.reference)?),
        payload_sha256: hash,
        payload_bytes: f.payload_bytes,
        chunk_count: f.chunk_count,
        chunk_index: f.chunk_index,
        data: hex::decode(&f.data_hex).map_err(|_| err("JOURNAL_CHUNK_HEX"))?,
    }
    .encode_to_vec())
}
pub fn decode_frame(raw: &[u8]) -> Result<Frame> {
    if raw.len() > 64 << 20 {
        return Err(err("JOURNAL_FRAME_LIMIT"));
    }
    let f = wire::JournalFrame::decode(raw).map_err(|_| err("JOURNAL_PROTOBUF_FRAME"))?;
    if f.schema_version != 1 || f.payload_sha256.len() != 32 {
        return Err(err("JOURNAL_PROTOBUF_FRAME"));
    }
    Ok(Frame {
        schema_version: f.schema_version,
        unit_id: f.unit_id,
        kind: f.kind,
        reference: wc::ref_from_proto(f.reference.ok_or_else(|| err("WIRE_REFERENCE_REQUIRED"))?)?,
        payload_sha256: hex::encode(f.payload_sha256),
        payload_bytes: f.payload_bytes,
        chunk_count: f.chunk_count,
        chunk_index: f.chunk_index,
        data_hex: hex::encode(f.data),
    })
}

pub fn encode_bootstrap(b: &Bootstrap) -> Result<Vec<u8>> {
    Ok(bootstrap_to_proto(b)?.encode_to_vec())
}

pub fn bootstrap_to_proto(b: &Bootstrap) -> Result<wire::OwnerBootstrap> {
    let cursor = cursor_to_proto(&b.cursor)?;
    Ok(wire::OwnerBootstrap {
        snapshot: Some(wc::snapshot_to_proto(&b.snapshot)?),
        cursor: Some(cursor),
    })
}

fn cursor_to_proto(cursor: &Cursor) -> Result<wire::JournalCursor> {
    if cursor.partition != 0 || cursor.topic.is_empty() || cursor.offset < 1 {
        return Err(err("BOOTSTRAP_CURSOR_IDENTITY"));
    }
    Ok(wire::JournalCursor {
        topic: cursor.topic.clone(),
        partition: cursor.partition,
        next_offset: cursor.offset,
    })
}
pub fn decode_bootstrap(raw: &[u8]) -> Result<Bootstrap> {
    if raw.len() > 64 << 20 {
        return Err(err("BOOTSTRAP_SIZE"));
    }
    let b = wire::OwnerBootstrap::decode(raw).map_err(|_| err("BOOTSTRAP_PROTOBUF"))?;
    bootstrap_from_proto(b)
}

pub fn bootstrap_from_proto(b: wire::OwnerBootstrap) -> Result<Bootstrap> {
    let c = b.cursor.ok_or_else(|| err("BOOTSTRAP_CURSOR_REQUIRED"))?;
    if c.partition != 0 || c.topic.is_empty() || c.next_offset < 1 {
        return Err(err("BOOTSTRAP_CURSOR_IDENTITY"));
    }
    Ok(Bootstrap {
        snapshot: wc::snapshot_from_proto(
            b.snapshot.ok_or_else(|| err("WIRE_SNAPSHOT_REQUIRED"))?,
        )?,
        cursor: Cursor {
            topic: c.topic,
            partition: c.partition,
            offset: c.next_offset,
        },
    })
}
