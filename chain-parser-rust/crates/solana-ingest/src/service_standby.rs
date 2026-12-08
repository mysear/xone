use super::{now_ms, Arc, Chain, ConfigSnapshot, Duration, Logger, Mutex, Parser, Store};
use prost::Message;
use serde_json::json;
use tokio::sync::watch;
use xone_domain::{err, Result};
use xone_kafka_transport::{
    decode_unit, encode_unit, standby_checkpoint_with_connection, validate_standby_transition,
    Cursor, Reader, TailMatch, Unit, UnitPosition,
};

const KEY: &[u8] = b"standby:checkpoint:v1";
const RECORD_VERSION: u32 = 1;
const ENVELOPE_LIMIT: usize = 1024;
const FRAMES_PER_TICK: usize = 32;
const READ_TIME: Duration = Duration::from_millis(100);
const MAX_REQUEST_TIME: Duration = Duration::from_secs(3);

#[derive(Clone, PartialEq, Message)]
struct Checkpoint {
    #[prost(uint32, tag = "1")]
    version: u32,
    #[prost(string, tag = "2")]
    topic: String,
    #[prost(int64, tag = "3")]
    next_offset: i64,
    #[prost(bytes, tag = "4")]
    unit: Vec<u8>,
    #[prost(message, optional, tag = "5")]
    position: Option<StoredPosition>,
}

#[derive(Clone, PartialEq, Message)]
struct StoredPosition {
    #[prost(int64, tag = "1")]
    begin_offset: i64,
    #[prost(string, tag = "2")]
    payload_sha256: String,
}

pub(crate) struct Takeover<'a> {
    pub authority_change: &'a watch::Sender<()>,
    pub store: &'a Arc<Mutex<Store>>,
    pub logger: &'a Logger,
}

#[derive(Default)]
struct Mirror {
    reader: Option<Reader>,
    anchor: Option<TailMatch>,
}

impl Parser {
    pub(super) fn standby_takeover(&self, chain: &str) -> Option<Takeover<'_>> {
        Some(Takeover {
            authority_change: self.standby.get(chain)?,
            store: self.stores.get(chain)?,
            logger: &self.logger,
        })
    }

    pub(super) async fn standby_permitted(&self, chain: &Chain) -> bool {
        if !self.standby.contains_key(&chain.key) || *self.stream_stop.borrow() {
            return false;
        }
        let Some(pg) = self.control.get() else {
            return false;
        };
        let control = &self.config.config.control;
        matches!(
            tokio::time::timeout(
                Duration::from_millis(control.renewal_ms).min(MAX_REQUEST_TIME),
                pg.standby_permitted(
                    &chain.key,
                    &chain.owner_service,
                    chain.assignment_version,
                    &control.instance_id,
                )
            )
            .await,
            Ok(Ok(true))
        )
    }

    pub(super) async fn run_standby_mirror(
        &self,
        chain: &Chain,
        mut authority_change: watch::Receiver<()>,
        mut stop: watch::Receiver<bool>,
    ) {
        let store = &self.stores[&chain.key];
        let interval =
            Duration::from_millis(self.config.config.journal.poll_interval_ms).max(READ_TIME);
        let mut mirror = Mirror::default();
        while !*stop.borrow() {
            authority_change.borrow_and_update();
            // Observe another live holder without attempting to acquire a lease.
            // A standby still mirrors when its own upstream is unavailable.
            let permitted = self.standby_permitted(chain).await;
            if !permitted || !matches!(authority_change.has_changed(), Ok(false)) {
                mirror = Mirror::default();
                tokio::select! {
                    _ = stop.changed() => (),
                    _ = tokio::time::sleep(interval) => (),
                    changed = authority_change.changed() => if changed.is_err() { break; },
                }
                continue;
            }

            let cfg = self.config.clone();
            let chain_input = chain.clone();
            let store = store.clone();
            let logger = self.logger.clone();
            let active = authority_change.clone();
            let stopped = stop.clone();
            let run = tokio::task::spawn_blocking(move || {
                let eligible = || !*stopped.borrow() && matches!(active.has_changed(), Ok(false));
                let result = mirror.step(&cfg, &chain_input, &store, &logger, eligible);
                if result.is_err() {
                    mirror.reader = None;
                }
                (mirror, result)
            })
            .await;
            let result = match run {
                Ok((next, result)) => {
                    mirror = next;
                    result
                }
                Err(_) => {
                    mirror = Mirror::default();
                    Err(err("STANDBY_MIRROR_TASK"))
                }
            };
            if let Err(error) = result {
                self.logger.event(
                    "debug",
                    "standby_checkpoint_failed",
                    json!({"chain_key": chain.key, "error_code": error.0}),
                );
            }

            tokio::select! {
                _ = stop.changed() => (),
                _ = tokio::time::sleep(interval) => (),
                changed = authority_change.changed() => {
                    if changed.is_err() { break; }
                    mirror = Mirror::default();
                }
            }
        }
    }
}

impl Mirror {
    fn step(
        &mut self,
        cfg: &ConfigSnapshot,
        chain: &Chain,
        store: &Arc<Mutex<Store>>,
        logger: &Logger,
        eligible: impl Fn() -> bool,
    ) -> Result<()> {
        let journal = &cfg.config.journal;
        let kafka = &journal.kafka;
        let timeout = Duration::from_millis(journal.request_timeout_ms).min(MAX_REQUEST_TIME);
        let max_bytes = journal.max_payload_bytes;
        let topic = kafka
            .topics
            .get(&chain.key)
            .ok_or_else(|| err("KAFKA_TOPIC_CONFIG"))?;

        if self.reader.is_none() && eligible() {
            let connection = kafka.connection(&cfg.root)?;
            let group = format!("xone-parser-standby.{}.{}", chain.key, kafka.replica_id);
            let read = |cursor| {
                standby_checkpoint_with_connection(
                    &connection,
                    &group,
                    topic,
                    cursor,
                    max_bytes,
                    kafka.max_tail_records,
                    timeout,
                )
            };
            let saved = read_local(store, chain, topic, max_bytes)?;
            let exact = match saved
                .as_ref()
                .filter(|checkpoint| !old_assignment(checkpoint, chain))
                .map(|checkpoint| read(Some(&checkpoint.cursor)))
            {
                Some(Ok(Some(checkpoint))) => {
                    let saved = saved
                        .as_ref()
                        .expect("exact read requires a saved checkpoint");
                    if encode_unit(&checkpoint.unit)? != encode_unit(&saved.unit)?
                        || saved
                            .position
                            .as_ref()
                            .is_some_and(|position| checkpoint.position.as_ref() != Some(position))
                    {
                        return Err(err("STANDBY_CHECKPOINT_CONFLICT"));
                    }
                    Some(checkpoint)
                }
                Some(Err(error))
                    if matches!(
                        error.0.as_str(),
                        "KAFKA_REANCHOR_REQUIRED" | "KAFKA_TAIL_BASELINE_NOT_FOUND"
                    ) =>
                {
                    None
                }
                Some(result) => result?,
                None => None,
            };
            if !eligible() {
                return Ok(());
            }
            let checkpoint = match exact {
                Some(checkpoint) => {
                    if self.anchor.is_none() {
                        log_checkpoint(logger, chain, "standby_checkpoint_resumed", &checkpoint);
                    }
                    checkpoint
                }
                None => {
                    let Some(checkpoint) = read(None)? else {
                        return Ok(());
                    };
                    if checkpoint.unit.snapshot.reference.block.chain_key == chain.key
                        && old_assignment(&checkpoint, chain)
                    {
                        return Ok(());
                    }
                    validate_checkpoint(&checkpoint, chain)?;
                    if let Some(saved) = &saved {
                        check_reanchor(saved, &checkpoint)?;
                    }
                    if !eligible() {
                        return Ok(());
                    }
                    persist(store, &checkpoint, max_bytes)?;
                    if eligible() {
                        log_checkpoint(logger, chain, "standby_checkpoint_applied", &checkpoint);
                    }
                    checkpoint
                }
            };
            self.anchor = Some(checkpoint);
            if !eligible() {
                return Ok(());
            }
            let anchor = self.anchor.as_ref().expect("checkpoint selected");
            self.reader = Some(Reader::open_standby_with_connection(
                &connection,
                &group,
                &anchor.cursor,
                &anchor.unit.snapshot.reference,
                max_bytes,
                kafka.max_tail_records,
                timeout,
            )?);
        }

        let Some(reader) = self.reader.as_mut() else {
            return Ok(());
        };
        if !eligible() {
            return Ok(());
        }
        reader.check_lag(timeout)?;
        let deadline = std::time::Instant::now() + READ_TIME;
        for _ in 0..FRAMES_PER_TICK {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() || !eligible() {
                break;
            }
            if let Some(unit) = reader.poll(remaining)? {
                let checkpoint = TailMatch {
                    unit,
                    cursor: reader.cursor(),
                    position: reader.unit_position().cloned(),
                };
                validate_checkpoint(&checkpoint, chain)?;
                let anchor = self.anchor.as_ref().expect("reader requires a checkpoint");
                if checkpoint.cursor.offset <= anchor.cursor.offset {
                    return Err(err("STANDBY_CHECKPOINT_CURSOR_REGRESSION"));
                }
                validate_standby_transition(&anchor.unit, &checkpoint.unit)?;
                if !eligible() {
                    break;
                }
                let advanced = checkpoint.unit.snapshot.reference.journal_seq
                    > anchor.unit.snapshot.reference.journal_seq;
                persist(store, &checkpoint, max_bytes)?;
                if advanced && eligible() {
                    log_checkpoint(logger, chain, "standby_checkpoint_applied", &checkpoint);
                }
                self.anchor = Some(checkpoint);
            }
        }
        Ok(())
    }
}

fn validate_checkpoint(checkpoint: &TailMatch, chain: &Chain) -> Result<()> {
    let snapshot = &checkpoint.unit.snapshot;
    if snapshot.reference.block.chain_key != chain.key {
        return Err(err("STANDBY_CHECKPOINT_CHAIN_MISMATCH"));
    }
    snapshot.validate(&chain.owner_service, chain.assignment_version)
}

fn old_assignment(checkpoint: &TailMatch, chain: &Chain) -> bool {
    checkpoint.unit.snapshot.reference.owner_assignment_version < chain.assignment_version
}

fn check_reanchor(saved: &TailMatch, next: &TailMatch) -> Result<()> {
    let old = &saved.unit.snapshot.reference;
    let new = &next.unit.snapshot.reference;
    if next.cursor.offset <= saved.cursor.offset
        || new.journal_seq <= old.journal_seq
        || new.writer_epoch < old.writer_epoch
        || new.canonical_epoch < old.canonical_epoch
        || new.online_generation < old.online_generation
    {
        return Err(err("STANDBY_CHECKPOINT_REANCHOR_REGRESSION"));
    }
    if new.journal_seq - old.journal_seq == 1 {
        return validate_standby_transition(&saved.unit, &next.unit);
    }
    if saved.unit.kind == "ONLINE_SCOPE_REVOKED" && new.online_generation == old.online_generation {
        return Err(err("STANDBY_CHECKPOINT_REVOKED_GENERATION"));
    }
    Ok(())
}

fn encode_checkpoint(checkpoint: &TailMatch, max_bytes: usize) -> Result<Vec<u8>> {
    let unit = encode_unit(&checkpoint.unit)?;
    if unit.len() > max_bytes || checkpoint.cursor.topic.len() >= ENVELOPE_LIMIT / 2 {
        return Err(err("STANDBY_CHECKPOINT_LIMIT"));
    }
    Ok(Checkpoint {
        version: RECORD_VERSION,
        topic: checkpoint.cursor.topic.clone(),
        next_offset: checkpoint.cursor.offset,
        unit,
        position: checkpoint.position.as_ref().map(|position| StoredPosition {
            begin_offset: position.begin_offset,
            payload_sha256: position.payload_sha256.clone(),
        }),
    }
    .encode_to_vec())
}

fn decode_checkpoint(raw: &[u8], topic: &str, max_bytes: usize) -> Result<TailMatch> {
    if raw.len() > max_bytes.saturating_add(ENVELOPE_LIMIT) {
        return Err(err("STANDBY_CHECKPOINT_LIMIT"));
    }
    let record = Checkpoint::decode(raw).map_err(|_| err("STANDBY_CHECKPOINT_CORRUPT"))?;
    if record.version != RECORD_VERSION || record.topic != topic || record.next_offset < 1 {
        return Err(err("STANDBY_CHECKPOINT_CORRUPT"));
    }
    if record.unit.len() > max_bytes {
        return Err(err("STANDBY_CHECKPOINT_LIMIT"));
    }
    if record.position.as_ref().is_some_and(|position| {
        position.begin_offset < 0
            || position.begin_offset >= record.next_offset
            || position.payload_sha256.len() != 64
            || !position
                .payload_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err(err("STANDBY_CHECKPOINT_POSITION"));
    }
    Ok(TailMatch {
        unit: decode_unit(&record.unit)?,
        cursor: Cursor {
            topic: record.topic,
            partition: 0,
            offset: record.next_offset,
        },
        position: record.position.map(|position| UnitPosition {
            begin_offset: position.begin_offset,
            payload_sha256: position.payload_sha256,
        }),
    })
}

pub(crate) fn read_warm_anchor(
    store: &Mutex<Store>,
    chain: &Chain,
    topic: &str,
    max_bytes: usize,
    max_age_ms: u64,
) -> Result<Option<TailMatch>> {
    let raw = {
        let store = store
            .try_lock()
            .map_err(|_| err("STANDBY_STORAGE_UNAVAILABLE"))?;
        local_bytes(&store)?
    };
    let Some(raw) = raw else {
        return Ok(None);
    };
    let checkpoint = decode_checkpoint(&raw, topic, max_bytes)?;
    validate_checkpoint(&checkpoint, chain)?;
    let now = now_ms();
    let timestamp = checkpoint.unit.snapshot.reference.block.timestamp_ms;
    if checkpoint.position.is_none()
        || timestamp > now.saturating_add(30_000)
        || now.saturating_sub(timestamp) > max_age_ms
    {
        return Ok(None);
    }
    Ok(Some(checkpoint))
}

fn local_bytes(store: &Store) -> Result<Option<Vec<u8>>> {
    if store.uncertain {
        return Err(err("STANDBY_STORAGE_UNAVAILABLE"));
    }
    store
        .db
        .get(KEY)
        .map_err(|_| err("STANDBY_CHECKPOINT_READ"))
}

fn read_local(
    store: &Mutex<Store>,
    chain: &Chain,
    topic: &str,
    max_bytes: usize,
) -> Result<Option<TailMatch>> {
    let raw = {
        let store = store
            .lock()
            .map_err(|_| err("STANDBY_STORAGE_UNAVAILABLE"))?;
        local_bytes(&store)?
    };
    raw.map(|raw| {
        let checkpoint = decode_checkpoint(&raw, topic, max_bytes)?;
        if checkpoint.unit.snapshot.reference.block.chain_key != chain.key
            || !old_assignment(&checkpoint, chain)
        {
            validate_checkpoint(&checkpoint, chain)?;
        }
        Ok(checkpoint)
    })
    .transpose()
}

fn persist(store: &Mutex<Store>, checkpoint: &TailMatch, max_bytes: usize) -> Result<()> {
    let raw = encode_checkpoint(checkpoint, max_bytes)?;
    let store = store
        .lock()
        .map_err(|_| err("STANDBY_STORAGE_UNAVAILABLE"))?;
    if store.uncertain {
        return Err(err("STANDBY_STORAGE_UNAVAILABLE"));
    }
    let mut options = rocksdb::WriteOptions::default();
    options.set_sync(true);
    store
        .db
        .put_opt(KEY, raw, &options)
        .map_err(|_| err("STANDBY_CHECKPOINT_WRITE"))
}

fn log_checkpoint(logger: &Logger, chain: &Chain, event: &str, checkpoint: &TailMatch) {
    let Unit { kind, snapshot, .. } = &checkpoint.unit;
    logger.event(
        "info",
        event,
        json!({"chain_key": chain.key, "journal_seq": snapshot.reference.journal_seq,
            "writer_epoch": snapshot.reference.writer_epoch, "offset": checkpoint.cursor.offset,
            "kind": kind}),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example(kind: &str) -> TailMatch {
        TailMatch {
            unit: Unit {
                snapshot: serde_json::from_str(include_str!(
                    "../../../test/fixtures/evm/baseline.json"
                ))
                .unwrap(),
                normalized_facts: None,
                kind: kind.to_owned(),
            },
            cursor: Cursor {
                topic: "standby-checkpoint".to_owned(),
                partition: 0,
                offset: 20,
            },
            position: None,
        }
    }

    #[test]
    fn restart_retains_reorg_and_revocation_barriers() {
        let mut saved = example("REORG_BEGIN");
        for (barrier, continuation) in [
            ("REORG_BEGIN", "REORG_COMMIT"),
            ("ONLINE_SCOPE_REVOKED", "ONLINE_BASELINE_COMMIT"),
        ] {
            saved.unit.kind = barrier.to_owned();
            let max_bytes = 1 << 20;
            let bytes = encode_checkpoint(&saved, max_bytes).unwrap();
            let restored = decode_checkpoint(&bytes, &saved.cursor.topic, max_bytes).unwrap();
            assert_eq!(restored.cursor, saved.cursor);
            assert_eq!(restored.unit.kind, barrier);
            assert!(decode_checkpoint(&bytes, "other-topic", max_bytes).is_err());

            let mut next = example("BLOCK_COMMIT");
            next.unit.snapshot.reference.journal_seq += 1;
            assert!(validate_standby_transition(&restored.unit, &next.unit).is_err());
            next.unit.kind = continuation.to_owned();
            if barrier == "ONLINE_SCOPE_REVOKED" {
                next.unit.snapshot.reference.online_generation += 1;
            }
            validate_standby_transition(&restored.unit, &next.unit).unwrap();
        }
    }

    #[test]
    fn retained_tail_reseed_must_advance_the_durable_cursor_and_reference() {
        let mut saved = example("BLOCK_COMMIT");
        let mut next = example("ONLINE_BASELINE_COMMIT");
        assert!(check_reanchor(&saved, &next).is_err());
        next.cursor.offset += 5;
        assert!(check_reanchor(&saved, &next).is_err());
        next.unit.snapshot.reference.journal_seq += 2;
        check_reanchor(&saved, &next).unwrap();
        saved.unit.kind = "ONLINE_SCOPE_REVOKED".to_owned();
        assert_eq!(
            check_reanchor(&saved, &next).unwrap_err().0,
            "STANDBY_CHECKPOINT_REVOKED_GENERATION"
        );
        next.unit.snapshot.reference.online_generation += 1;
        check_reanchor(&saved, &next).unwrap();
    }

    #[test]
    fn checkpoint_codec_preserves_exact_begin_and_reads_legacy_records() {
        let mut checkpoint = example("BLOCK_COMMIT");
        let max_bytes = 1 << 20;
        let old = encode_checkpoint(&checkpoint, max_bytes).unwrap();
        assert!(decode_checkpoint(&old, &checkpoint.cursor.topic, max_bytes)
            .unwrap()
            .position
            .is_none());

        checkpoint.position = Some(UnitPosition {
            begin_offset: 0,
            payload_sha256: "f".repeat(64),
        });
        let positional = encode_checkpoint(&checkpoint, max_bytes).unwrap();
        let restored = decode_checkpoint(&positional, &checkpoint.cursor.topic, max_bytes).unwrap();
        assert_eq!(restored.position, checkpoint.position);
        assert_eq!(restored.cursor, checkpoint.cursor);

        checkpoint.position.as_mut().unwrap().begin_offset = checkpoint.cursor.offset;
        let invalid = encode_checkpoint(&checkpoint, max_bytes).unwrap();
        assert!(decode_checkpoint(&invalid, &checkpoint.cursor.topic, max_bytes).is_err());
    }
}
