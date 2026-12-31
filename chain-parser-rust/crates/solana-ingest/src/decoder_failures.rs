//! Durable diagnostics for Yellowstone frames already captured by FrameWal.

use crate::stream::{
    buffered_control_event, diagnostic_slot, frame_payload_offset, project_yellowstone, wal_key,
    CapturedFrame, StreamLimits, YellowstoneEvent,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    future::Future,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::watch;
use xone_config::ConfigSnapshot;
use xone_domain::{err, Result};
use xone_kafka_transport::decoder::DecoderProducer;
use xone_observability::{now_ms, Logger};

const MAX_PENDING: usize = 4096;
const BATCH: usize = 16;
const RETRY: Duration = Duration::from_secs(5);
static PERSIST_TMP: AtomicU64 = AtomicU64::new(0);

// Exactly ingest.DecoderFailure in chain-parser-go. v1 is the topic version.
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Envelope {
    chain: String,
    event_id: String,
    height: u64,
    stage: String,
    code: String,
    scope: String,
    raw_object: String,
    archive_object: String,
    sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    event: Envelope,
    source_id: String,
    session_id: String,
    first_seen_ms: u64,
    slot: Option<u64>,
    offset: usize,
    length: usize,
    sequence: u64,
    record_sha256: String,
}

// Only errors from the strict wire projector, never transport, capacity,
// scope, startup-mode, certification, or aggregate bank validation failures.
fn content_error(code: &str) -> bool {
    matches!(
        code,
        "STREAM_PROTO_INVALID"
            | "STREAM_PROJECTION_LIMIT"
            | "STREAM_UNSUPPORTED_PROTO_FIELD"
            | "STREAM_BANK_ID_UNAVAILABLE"
            | "STREAM_UNKNOWN_SLOT_STATUS"
            | "STREAM_SLOT_BANK_AMBIGUITY"
            | "STREAM_UNSUPPORTED_EVENT"
            | "STREAM_PROVIDER_ENTRY_LAYOUT"
            | "STREAM_PROVIDER_BLOCK_COUNT"
            | "STREAM_PROVIDER_BLOCK_CONFLICT"
            | "STREAM_TRANSACTION_ACCOUNT_LAYOUT"
            | "STREAM_TRANSACTION_INSTRUCTION_INDEX"
            | "STREAM_TRANSACTION_FAILURE_INDEX"
            | "STREAM_TRANSACTION_INNER_GROUP"
            | "STREAM_TRANSACTION_INNER_STACK_HEIGHT"
            | "STREAM_TRANSACTION_ERROR_PAYLOAD"
            | "STREAM_TRANSACTION_LAMPORT_BALANCES"
            | "STREAM_TRANSACTION_LOG_MESSAGES"
            | "STREAM_TRANSACTION_RETURN_DATA"
            | "STREAM_TRANSACTION_TOKEN_BALANCES"
            | "STREAM_TRANSACTION_SIGNATURE_MISMATCH"
            | "STREAM_TRANSACTION_SIGNATURE_INVALID"
            | "YELLOWSTONE_PING_FORMAT"
    )
}

fn safe_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn local_id(id: &str) -> String {
    if safe_id(id) {
        id.to_owned()
    } else {
        hex::encode(Sha256::digest(id))
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn queue_io() -> xone_domain::Error {
    err("DECODER_QUEUE_IO")
}

fn frame_range(sequence: u64, offset: usize, length: usize) -> String {
    format!("{}#{offset}:{length}", wal_key(sequence))
}

fn envelope(
    chain: &str,
    segment: &str,
    code: &str,
    sha256: &str,
    slot: Option<u64>,
    range: String,
    record_sha256: &str,
) -> Result<Envelope> {
    let raw_object = format!("{segment}/{range}");
    // Rotation reuses the active path and sequence. Identify the exact
    // RocksDB value by its record hash, independently of directory renames.
    let archive_object = format!("{segment}.archives#{record_sha256}/{range}");
    let identity =
        serde_json::to_vec(&(chain, sha256, &raw_object, code)).map_err(|_| queue_io())?;
    Ok(Envelope {
        chain: chain.into(),
        event_id: hex::encode(Sha256::digest(identity)),
        height: slot.unwrap_or_default(),
        stage: "decode".into(),
        code: code.into(),
        scope: chain.into(),
        raw_object,
        archive_object,
        sha256: sha256.into(),
    })
}

const PERSIST_RETRY: Duration = Duration::from_millis(100);
const SENT_LIMIT: usize = 8192;
const SENT_TARGET: usize = SENT_LIMIT * 3 / 4;

struct Work {
    id: String,
    entry: Arc<Pending>,
}

enum Command {
    Work(Work),
    #[cfg(test)]
    Flush(std::sync::mpsc::SyncSender<()>),
}

pub(crate) struct DecoderFailures {
    chain: String,
    segment: String,
    directory: PathBuf,
    capacity: usize,
    dropped: Arc<AtomicU64>,
    retrying: Arc<AtomicU64>,
    pending: Arc<Mutex<BTreeMap<String, Arc<Pending>>>>,
    known: Arc<Mutex<std::collections::BTreeSet<String>>>,
    sent_count: Arc<std::sync::atomic::AtomicUsize>,
    enabled: bool,
    tx: Option<std::sync::mpsc::SyncSender<Command>>,
    join: Mutex<Option<std::thread::JoinHandle<()>>>,
    #[cfg(test)]
    test_block_persist: Arc<std::sync::atomic::AtomicBool>,
}

impl DecoderFailures {
    pub(crate) fn new(wal_path: &Path, chain: &str) -> Self {
        Self::build(wal_path, chain, true)
    }

    pub(crate) fn disabled(wal_path: &Path, chain: &str) -> Self {
        Self::build(wal_path, chain, false)
    }

    fn build(wal_path: &Path, chain: &str, enabled: bool) -> Self {
        let directory = wal_path.with_extension("decoder");
        let pending = Arc::new(Mutex::new(BTreeMap::new()));
        let known = Arc::new(Mutex::new(std::collections::BTreeSet::new()));
        let dropped = Arc::new(AtomicU64::new(0));
        let sent_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        #[cfg(test)]
        let test_block_persist = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut queue = Self {
            chain: chain.into(),
            segment: wal_path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            directory,
            capacity: MAX_PENDING,
            dropped,
            retrying: Arc::new(AtomicU64::new(0)),
            pending,
            known,
            sent_count,
            enabled,
            tx: None,
            join: Mutex::new(None),
            #[cfg(test)]
            test_block_persist,
        };
        if enabled {
            queue.recover();
            // Admission uses known for queued, retrying and durable events together.
            let (tx, rx) = std::sync::mpsc::sync_channel(MAX_PENDING);
            let directory = queue.directory.clone();
            let pending = queue.pending.clone();
            let known = queue.known.clone();
            let dropped = queue.dropped.clone();
            let retrying = queue.retrying.clone();
            #[cfg(test)]
            let test_block_persist = queue.test_block_persist.clone();
            let join = std::thread::Builder::new()
                .name("xone-decoder-outbox".into())
                .spawn(move || {
                    run_persistence(rx, &retrying, &dropped, |work| {
                        process_work(
                            &directory,
                            &pending,
                            &known,
                            work,
                            #[cfg(test)]
                            &test_block_persist,
                        )
                    });
                })
                .ok();
            queue.tx = Some(tx);
            *queue.join.lock().unwrap() = join;
        }
        queue
    }

    fn recover(&mut self) {
        let sent = self.directory.join("sent");
        if let Ok(files) = fs::read_dir(&self.directory) {
            for file in files.flatten() {
                let path = file.path();
                let name = file.file_name().to_string_lossy().into_owned();
                if name.starts_with('.')
                    && name.contains(".tmp-")
                    && file.file_type().is_ok_and(|ty| ty.is_file())
                {
                    let _ = fs::remove_file(path);
                }
            }
        }
        let mut sent_count = 0usize;
        if let Ok(files) = fs::read_dir(&sent) {
            sent_count = files
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .count();
        }
        self.sent_count.store(sent_count, Ordering::Relaxed);
        prune_sent(&sent, &self.sent_count, SENT_LIMIT, SENT_TARGET);
        let Ok(files) = fs::read_dir(&self.directory) else {
            return;
        };
        let mut pending = self.pending.lock().unwrap();
        let mut known = self.known.lock().unwrap();
        for file in files.flatten() {
            let path = file.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let entry = if meta.is_file() && meta.len() <= 8192 {
                fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Pending>(&bytes).ok())
            } else {
                None
            };
            let Some(entry) = entry.filter(|entry| {
                entry.event.event_id == id
                    && content_error(&entry.event.code)
                    && valid_digest(&entry.event.sha256)
                    && valid_digest(&entry.record_sha256)
                    && safe_id(&entry.source_id)
                    && safe_id(&entry.session_id)
                    && entry.first_seen_ms > 0
                    && entry.sequence > 0
                    && (4..=4096).contains(&entry.offset)
                    && envelope(
                        &self.chain,
                        &self.segment,
                        &entry.event.code,
                        &entry.event.sha256,
                        entry.slot,
                        frame_range(entry.sequence, entry.offset, entry.length),
                        &entry.record_sha256,
                    )
                    .is_ok_and(|e| e == entry.event)
            }) else {
                let _ = fs::rename(&path, path.with_extension("corrupt"));
                continue;
            };
            if sent.join(id).is_file() {
                let _ = fs::remove_file(&path);
            } else if pending.len() < self.capacity {
                known.insert(id.into());
                pending.insert(id.into(), Arc::new(entry));
            }
        }
    }

    pub(crate) fn project(
        &self,
        record: &CapturedFrame,
        limits: StreamLimits,
    ) -> Result<YellowstoneEvent> {
        project_yellowstone(record, limits).inspect_err(|e| self.record(record, limits, &e.0))
    }

    pub(crate) fn control(
        &self,
        record: &CapturedFrame,
        limits: StreamLimits,
    ) -> Result<Option<YellowstoneEvent>> {
        buffered_control_event(record, limits).inspect_err(|e| self.record(record, limits, &e.0))
    }

    pub(crate) fn record(&self, record: &CapturedFrame, limits: StreamLimits, code: &str) {
        if !self.enabled || !content_error(code) {
            return;
        }
        let frame = &record.frame;
        let sha256 = hex::encode(Sha256::digest(&frame.protobuf));
        let slot = diagnostic_slot(record, limits);
        let Ok(offset) = frame_payload_offset(&self.chain, record, &sha256) else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Ok(event) = envelope(
            &self.chain,
            &self.segment,
            code,
            &sha256,
            slot,
            frame_range(record.cursor.sequence, offset, frame.protobuf.len()),
            &record.cursor.record_sha256,
        ) else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let id = event.event_id.clone();
        let mut known = self.known.lock().unwrap();
        if known.contains(&id) {
            return;
        }
        if known.len() >= self.capacity {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let entry = Arc::new(Pending {
            event,
            slot,
            offset,
            length: frame.protobuf.len(),
            sequence: record.cursor.sequence,
            record_sha256: record.cursor.record_sha256.clone(),
            source_id: local_id(&frame.source.source_id),
            session_id: local_id(&frame.source.session_id),
            first_seen_ms: now_ms(),
        });
        known.insert(id.clone());
        let Some(tx) = &self.tx else {
            known.remove(&id);
            return;
        };
        match tx.try_send(Command::Work(Work {
            id: id.clone(),
            entry,
        })) {
            Ok(()) => {}
            Err(_) => {
                known.remove(&id);
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(test)]
    fn wait_for_worker(&self) {
        let Some(tx) = &self.tx else { return };
        let (done, rx) = std::sync::mpsc::sync_channel(0);
        tx.send(Command::Flush(done)).unwrap();
        rx.recv().unwrap();
    }

    async fn publish_pending(&self, publisher: &impl DecoderPublisher) -> Result<usize> {
        let batch: Vec<_> = self
            .pending
            .lock()
            .map_err(|_| queue_io())?
            .values()
            .take(BATCH)
            .cloned()
            .collect();
        for entry in &batch {
            let id = &entry.event.event_id;
            let key = format!("{}/{}", entry.event.chain, id);
            let body = serde_json::to_vec(&entry.event).map_err(|_| queue_io())?;
            publisher.publish(&key, &body).await?;
            self.acknowledge(id).map_err(|_| queue_io())?;
            self.pending.lock().map_err(|_| queue_io())?.remove(id);
            self.known.lock().map_err(|_| queue_io())?.remove(id);
        }
        Ok(batch.len())
    }

    fn acknowledge(&self, id: &str) -> io::Result<()> {
        let sent = self.directory.join("sent");
        fs::create_dir_all(&sent)?;
        let marker = sent.join(id);
        let created = if marker.try_exists()? {
            false
        } else {
            File::create_new(&marker)?.sync_all()?;
            true
        };
        if created {
            self.sent_count.fetch_add(1, Ordering::Relaxed);
        }
        if self.sent_count.load(Ordering::Relaxed) > SENT_LIMIT {
            prune_sent(&sent, &self.sent_count, SENT_LIMIT, SENT_TARGET);
        }
        File::open(&sent)?.sync_all()?;
        let directory = File::open(&self.directory);
        if let Ok(directory) = directory {
            directory.sync_all()?;
        }
        let path = self.directory.join(format!("{id}.json"));
        if path.try_exists()? {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

// Failed writes keep their known reservation, so a replay cannot replace the
// first occurrence and the retry list cannot exceed MAX_PENDING. Only durable
// entries may enter pending. A crash can lose all volatile work (including
// channel contents); only a subsequent replay of retained WAL can recreate it.
fn run_persistence(
    rx: Receiver<Command>,
    retrying: &AtomicU64,
    dropped: &AtomicU64,
    persist: impl Fn(&Work) -> io::Result<()>,
) {
    let mut deferred = Vec::new();
    let mut delay = PERSIST_RETRY;
    let mut deadline = Instant::now();
    loop {
        let command = if deferred.is_empty() {
            rx.recv().ok()
        } else {
            // Check the deadline even when new work keeps the channel busy.
            let wait = deadline.checked_duration_since(Instant::now());
            match wait.map(|timeout| rx.recv_timeout(timeout)) {
                Some(Ok(command)) => Some(command),
                Some(Err(RecvTimeoutError::Disconnected)) => None,
                None | Some(Err(RecvTimeoutError::Timeout)) => {
                    deferred.retain(|work| persist(work).is_err());
                    retrying.store(deferred.len() as u64, Ordering::Relaxed);
                    delay = (delay * 2).min(RETRY);
                    deadline = Instant::now() + delay;
                    continue;
                }
            }
        };
        match command {
            Some(Command::Work(work)) => {
                if persist(&work).is_err() {
                    if deferred.is_empty() {
                        delay = PERSIST_RETRY;
                        deadline = Instant::now() + delay;
                    }
                    deferred.push(work);
                    retrying.store(deferred.len() as u64, Ordering::Relaxed);
                }
            }
            #[cfg(test)]
            Some(Command::Flush(done)) => {
                let _ = done.send(());
            }
            None => {
                // The sender is gone and the channel drained. Make one final
                // attempt without waiting out the backoff. Count abandoned
                // events, never failed attempts or a slow shutdown.
                deferred.retain(|work| persist(work).is_err());
                dropped.fetch_add(deferred.len() as u64, Ordering::Relaxed);
                retrying.store(0, Ordering::Relaxed);
                return;
            }
        }
    }
}

fn process_work(
    directory: &Path,
    pending: &Mutex<BTreeMap<String, Arc<Pending>>>,
    known: &Mutex<std::collections::BTreeSet<String>>,
    work: &Work,
    #[cfg(test)] block: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    let id = &work.id;
    let sent = directory.join("sent");
    if sent.join(id).is_file() {
        known.lock().unwrap().remove(id);
        return Ok(());
    }
    let data = serde_json::to_vec(&*work.entry).map_err(io::Error::other)?;
    persist_file(
        directory,
        id,
        &data,
        #[cfg(test)]
        block,
    )?;
    pending.lock().unwrap().insert(id.clone(), work.entry.clone());
    Ok(())
}

fn persist_file(
    directory: &Path,
    id: &str,
    data: &[u8],
    #[cfg(test)] block: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    #[cfg(test)]
    while block.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(5));
    }
    if !directory.try_exists()? {
        fs::create_dir_all(directory)?;
        if let Some(parent) = directory.parent() {
            File::open(parent)?.sync_all()?;
        }
    }
    let path = directory.join(format!("{id}.json"));
    let tmp = directory.join(format!(
        ".{id}.tmp-{}",
        PERSIST_TMP.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = File::create_new(&tmp)?;
    if let Err(error) = file
        .write_all(data)
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&tmp, path))
    {
        let _ = fs::remove_file(tmp);
        return Err(error);
    }
    File::open(directory)?.sync_all()
}

fn prune_sent(sent: &Path, count: &std::sync::atomic::AtomicUsize, limit: usize, target: usize) {
    let mut entries: Vec<_> = fs::read_dir(sent)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .collect();
    let current = entries.len();
    if current <= limit {
        count.store(current, Ordering::Relaxed);
        return;
    }
    entries.sort_by_key(|e| (e.metadata().and_then(|m| m.modified()).ok(), e.file_name()));
    let remove = current.saturating_sub(target);
    for entry in entries.into_iter().take(remove) {
        let _ = fs::remove_file(entry.path());
    }
    let remaining = fs::read_dir(sent)
        .map(|files| {
            files
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .count()
        })
        .unwrap_or(0);
    count.store(remaining, Ordering::Relaxed);
}

impl Drop for DecoderFailures {
    fn drop(&mut self) {
        drop(self.tx.take());
        let start = Instant::now();
        let Some(handle) = self.join.lock().unwrap().take() else {
            return;
        };
        while !handle.is_finished() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
}

trait DecoderPublisher {
    fn publish(&self, key: &str, body: &[u8]) -> impl Future<Output = Result<()>> + Send;
}

impl DecoderPublisher for DecoderProducer {
    async fn publish(&self, key: &str, body: &[u8]) -> Result<()> {
        DecoderProducer::publish(self, key, body).await
    }
}

fn should_warn(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|time| now.duration_since(time) < Duration::from_secs(60)) {
        return false;
    }
    *last = Some(now);
    true
}

struct DeferredCounts {
    dropped: u64,
    retrying: u64,
}

async fn run_worker<P: DecoderPublisher>(
    queues: &BTreeMap<String, Arc<DecoderFailures>>,
    mut stop: watch::Receiver<bool>,
    open: impl Fn() -> Result<P>,
    warn: impl Fn(&str, DeferredCounts),
) {
    let mut ticks = tokio::time::interval(RETRY);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut producer = None;
    let mut warnings = BTreeMap::new();
    while !*stop.borrow() {
        tokio::select! {
            biased;
            _ = stop.changed() => return,
            _ = ticks.tick() => {}
        }
        for (chain, queue) in queues {
            let send = async {
                if queue.pending.lock().map_err(|_| queue_io())?.is_empty() {
                    return Ok(0);
                }
                let client = match &producer {
                    Some(client) => client,
                    None => producer.insert(open()?),
                };
                queue.publish_pending(client).await
            };
            let result = tokio::select! {
                biased;
                _ = stop.changed() => return,
                result = send => result,
            };
            let retrying = queue.retrying.load(Ordering::Relaxed);
            if (result.is_err() || retrying != 0 || queue.dropped.load(Ordering::Relaxed) != 0)
                && should_warn(warnings.entry(chain).or_default(), Instant::now())
            {
                warn(
                    chain,
                    DeferredCounts {
                        dropped: queue.dropped.swap(0, Ordering::Relaxed),
                        retrying,
                    },
                );
            }
        }
    }
}

// Keep file synchronization, TLS loading and librdkafka client teardown off
// Tokio's scheduler. The parser joins this task with its other stream workers.
pub(crate) fn start(
    queues: Arc<BTreeMap<String, Arc<DecoderFailures>>>,
    config: Arc<ConfigSnapshot>,
    logger: Logger,
    stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        let kafka = &config.config.journal.kafka;
        tokio::runtime::Handle::current().block_on(run_worker(
            &queues,
            stop,
            || DecoderProducer::new(&kafka.connection(&config.root)?, &kafka.topics),
            |chain, counts| {
                logger.event(
                    "warn",
                    "decoder_deadletter_deferred",
                    serde_json::json!({
                        "chain_key":chain,
                        "dropped":counts.dropped,
                        "retrying":counts.retrying
                    }),
                )
            },
        ))
    })
}

#[cfg(test)]
mod worker_tests {
    use super::*;

    #[test]
    fn deferred_warnings_are_limited_to_one_per_minute() {
        let mut last = None;
        let first = Instant::now();
        assert!(should_warn(&mut last, first));
        assert!(!should_warn(&mut last, first + RETRY));
        assert!(should_warn(&mut last, first + Duration::from_secs(60)));
    }
}

#[cfg(test)]
mod tests {
    use super::{envelope, frame_range, prune_sent, DecoderFailures, DecoderPublisher};
    use crate::{
        async_frame_wal::StreamWalWriter,
        service::Parser,
        stream::{
            frame_payload_offset, project_yellowstone, CapturedFrame, FrameWal, FrameWalLimits,
            RawFrame, SourceSession, StreamLimits, WalCursor, YellowstoneEvent,
        },
    };
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        path::PathBuf,
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    use xone_domain::{err, Result};
    use xone_observability::now_ms;

    const CHAIN: &str = "solana:localnet";
    const LIMITS: StreamLimits = StreamLimits {
        max_bytes: 65536,
        max_slots: 8,
        max_updates: 100,
    };
    // Account update for slot 42, bank 1. AccountInfo lacks the required public key.
    const ACCOUNT: &[u8] = &[0x12, 6, 0x0a, 0, 0x10, 42, 0x20, 1];
    const PING: &[u8] = &[0x32, 0];
    const BAD: &[u8] = b"\0https://secret.invalid/?token=do-not-persist";

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    impl Temp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
            let root =
                std::env::temp_dir().join(format!("xone-decoder-{}-{nonce}", std::process::id()));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn path(&self) -> PathBuf {
            self.0.join("solana-localnet")
        }

        fn wal(&self) -> FrameWal {
            let limits = FrameWalLimits {
                max_frame_bytes: 4096,
                max_total_bytes: 65536,
                max_records: 16,
            };
            FrameWal::open(&self.path(), CHAIN, limits).unwrap()
        }

        fn queue(&self) -> DecoderFailures {
            DecoderFailures::new(&self.path(), CHAIN)
        }
    }

    fn frame(sequence: u64, bytes: &[u8]) -> RawFrame {
        RawFrame {
            source: SourceSession {
                source_id: "validator-1".into(),
                session_id: "session-abc".into(),
            },
            sequence,
            receive_timestamp_ms: now_ms(),
            protobuf: bytes.to_vec(),
        }
    }

    fn capture(wal: &mut FrameWal, bytes: &[u8]) -> CapturedFrame {
        let cursor = wal.capture(frame(wal.len() + 1, bytes)).unwrap();
        wal.read(cursor.sequence).unwrap()
    }

    fn reject(queue: &DecoderFailures, receipt: &CapturedFrame) {
        assert_eq!(
            queue.project(receipt, LIMITS).unwrap_err().0,
            "STREAM_PROTO_INVALID"
        );
    }

    fn pending(queue: &DecoderFailures) -> Vec<PathBuf> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let paths = if !queue.directory.exists() {
                vec![]
            } else {
                fs::read_dir(&queue.directory)
                    .unwrap()
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
                    .collect()
            };
            let known = queue.known.lock().unwrap().len();
            let durable = queue.pending.lock().unwrap().len();
            if paths.len() >= known && durable >= known
                || std::time::Instant::now() >= deadline
                || known == 0
            {
                return paths;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn single(queue: &DecoderFailures) -> PathBuf {
        let paths = pending(queue);
        assert_eq!(paths.len(), 1);
        paths[0].clone()
    }

    #[derive(Default)]
    struct Sink {
        attempts: Mutex<Vec<(String, Vec<u8>)>>,
        offline: bool,
    }

    impl DecoderPublisher for Sink {
        async fn publish(&self, key: &str, body: &[u8]) -> Result<()> {
            self.attempts
                .lock()
                .unwrap()
                .push((key.into(), body.into()));
            if self.offline {
                return Err(err("TEST_PUBLISH_FAILED"));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn durable_account_failure_matches_wal_bytes_and_go_decoder_failure() {
        let tmp = Temp::new();
        let queue = tmp.queue();
        let writer = StreamWalWriter::open(tmp.wal(), 5000).unwrap();
        let receipt = writer.capture(frame(1, ACCOUNT)).await.unwrap();
        let before = now_ms();
        reject(&queue, &receipt);
        let path = single(&queue);
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["source_id"], "validator-1");
        assert_eq!(saved["session_id"], "session-abc");
        assert_eq!(saved["slot"], 42);
        assert!((before..=now_ms()).contains(&saved["first_seen_ms"].as_u64().unwrap()));
        writer.close().await.unwrap();

        let sink = Sink::default();
        assert_eq!(queue.publish_pending(&sink).await.unwrap(), 1);
        let sent = sink.attempts.lock().unwrap();
        let (key, body) = &sent[0];
        let event: Value = serde_json::from_slice(body).unwrap();
        let raw = event["raw_object"].as_str().unwrap();
        let (location, range) = raw.split_once('#').unwrap();
        let (segment, db_key) = location.split_once('/').unwrap();
        assert_eq!(segment, "solana-localnet");
        assert_eq!(db_key, "frame/00000000000000000001");
        let (offset, length) = range.split_once(':').unwrap();
        let offset = offset.parse::<usize>().unwrap();
        let length = length.parse::<usize>().unwrap();
        assert_eq!(saved["offset"], offset);
        assert_eq!(saved["length"], length);
        let db = rocksdb::DB::open_for_read_only(
            &rocksdb::Options::default(),
            tmp.0.join(segment),
            false,
        )
        .unwrap();
        let value = db.get(db_key).unwrap().unwrap();
        assert_eq!(
            offset,
            4 + u32::from_be_bytes(value[..4].try_into().unwrap()) as usize
        );
        let bytes = &value[offset..offset + length];
        assert_eq!(bytes, ACCOUNT);
        let digest = hex::encode(Sha256::digest(bytes));
        let record = hex::encode(Sha256::digest(&value));
        let identity = json!([CHAIN, digest, raw, "STREAM_PROTO_INVALID"]);
        let id = hex::encode(Sha256::digest(serde_json::to_vec(&identity).unwrap()));
        assert_eq!(key, &format!("{CHAIN}/{id}"));
        assert_eq!(path.file_stem().unwrap(), id.as_str());
        // Go internal/ingest/decoder_outbox.go has exactly these nine fields.
        assert_eq!(
            event,
            json!({
                "chain": CHAIN, "event_id": id, "height": 42,
                "stage": "decode", "code": "STREAM_PROTO_INVALID", "scope": CHAIN,
                "raw_object": raw, "sha256": digest,
                "archive_object": format!("{segment}.archives#{record}/{db_key}#{range}")
            })
        );
        assert_eq!(saved["event"], event);
    }

    #[tokio::test]
    async fn replay_preserves_first_occurrence_and_deduplicates_even_after_ack() {
        let tmp = Temp::new();
        let mut wal = tmp.wal();
        let queue = tmp.queue();
        let first = capture(&mut wal, BAD);
        reject(&queue, &first);
        let file = single(&queue);
        let saved = fs::read_to_string(&file).unwrap();
        assert!(!saved.contains("secret.invalid"));
        assert!(!saved.contains("do-not-persist"));
        // Make a replacement of the original first_seen_ms observable.
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        for _ in 0..3 {
            wal.replay_from(&WalCursor::start(), |record| {
                reject(&queue, &record);
                Ok(())
            })
            .unwrap();
            queue.wait_for_worker();
            assert_eq!(single(&queue), file);
            assert_eq!(fs::read_to_string(&file).unwrap(), saved);
        }
        reject(&queue, &capture(&mut wal, ACCOUNT));
        assert_eq!(pending(&queue).len(), 2);
        let sink = Sink::default();
        assert_eq!(queue.publish_pending(&sink).await.unwrap(), 2);
        drop(queue);
        let reopened = tmp.queue();
        reject(&reopened, &first);
        assert_eq!(reopened.publish_pending(&sink).await.unwrap(), 0);
        let sent = sink.attempts.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0].0, sent[1].0);
    }

    #[tokio::test]
    async fn cancelled_after_send_retries_identical_bytes_even_after_wal_reclamation() {
        struct Interrupted(Sink, tokio::sync::Notify);
        impl DecoderPublisher for Interrupted {
            async fn publish(&self, key: &str, body: &[u8]) -> Result<()> {
                self.0.publish(key, body).await?;
                self.1.notify_one();
                std::future::pending().await
            }
        }

        let tmp = Temp::new();
        let queue = tmp.queue();
        let receipt = capture(&mut tmp.wal(), BAD);
        reject(&queue, &receipt);
        let _ = single(&queue);
        let sink = Interrupted(Sink::default(), tokio::sync::Notify::new());
        tokio::select! {
            result = queue.publish_pending(&sink) => panic!("premature ack: {result:?}"),
            _ = sink.1.notified() => {}
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => panic!("no send"),
        }
        assert_eq!(sink.0.attempts.lock().unwrap().len(), 1);
        drop(queue);
        fs::remove_dir_all(tmp.path()).unwrap();
        assert_eq!(tmp.queue().publish_pending(&sink.0).await.unwrap(), 1);
        assert_eq!(tmp.queue().publish_pending(&sink.0).await.unwrap(), 0);
        let sent = sink.0.attempts.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1]);
        let body: Value = serde_json::from_slice(&sent[0].1).unwrap();
        assert_eq!(body["height"], 0);
        assert!(!String::from_utf8_lossy(&sent[0].1).contains("secret.invalid"));
    }

    #[test]
    fn malformed_instruction_records_slot_and_redacts_unsafe_source_identifiers() {
        // Program index 256 is out of range for a CompiledInstruction.
        fn nested(tag: u8, bytes: &[u8]) -> Vec<u8> {
            assert!(bytes.len() < 128);
            [vec![tag << 3 | 2, bytes.len() as u8], bytes.to_vec()].concat()
        }
        let message = [nested(1, &[]), nested(3, &[1; 32]), nested(4, &[8, 128, 2])].concat();
        let info = [nested(1, &[2; 64]), nested(3, &nested(2, &message))].concat();
        let tx = [nested(1, &info), vec![16, 43, 24, 1]].concat();
        let mut input = frame(1, &nested(4, &tx));
        input.source.source_id = "https://secret.invalid".into();
        input.source.session_id = "token=do-not-persist".into();
        let tmp = Temp::new();
        let mut wal = tmp.wal();
        let cursor = wal.capture(input).unwrap();
        let queue = tmp.queue();
        reject(&queue, &wal.read(cursor.sequence).unwrap());
        let saved = fs::read_to_string(single(&queue)).unwrap();
        assert!(!saved.contains("secret.invalid"));
        assert!(!saved.contains("do-not-persist"));
        let saved: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(saved["event"]["height"], 43);
    }

    #[test]
    fn valid_frames_and_non_decode_errors_are_ignored() {
        let tmp = Temp::new();
        let queue = tmp.queue();
        let receipt = capture(&mut tmp.wal(), PING);
        assert_eq!(
            queue.project(&receipt, LIMITS).unwrap(),
            YellowstoneEvent::Heartbeat
        );
        for code in [
            "YELLOWSTONE_DISCONNECTED",
            "YELLOWSTONE_IDLE_DEADLINE",
            "STREAM_NATIVE_MANIFEST_TIMEOUT",
            "STREAM_ACCOUNT_STATE_CANCELLED",
            "STREAM_SCOPE_CHANGED",
            "STREAM_WAL_CAPACITY",
        ] {
            queue.record(&receipt, LIMITS, code);
        }
        assert!(pending(&queue).is_empty());
        let malformed = capture(&mut tmp.wal(), BAD);
        assert_eq!(
            queue.control(&malformed, LIMITS).unwrap_err().0,
            "STREAM_PROTO_INVALID"
        );
        reject(&queue, &malformed);
        assert_eq!(pending(&queue).len(), 1);
    }

    #[test]
    fn full_queue_drops_newest_and_counts_only_distinct_overflow() {
        let tmp = Temp::new();
        let mut wal = tmp.wal();
        let mut queue = tmp.queue();
        queue.capacity = 1;
        let first = capture(&mut wal, BAD);
        reject(&queue, &first);
        let original = single(&queue);
        reject(&queue, &first);
        assert_eq!(queue.dropped.load(Ordering::Relaxed), 0);
        reject(&queue, &capture(&mut wal, ACCOUNT));
        assert_eq!(queue.dropped.load(Ordering::Relaxed), 1);
        assert_eq!(single(&queue), original);
    }

    #[test]
    fn failed_persistence_retries_without_replay_and_survives_reopen() {
        let tmp = Temp::new();
        let queue = tmp.queue();
        let bad = capture(&mut tmp.wal(), BAD);
        fs::write(&queue.directory, b"ENOTDIR").unwrap();
        reject(&queue, &bad);
        queue.wait_for_worker();
        assert_eq!(queue.dropped.load(Ordering::Relaxed), 0);
        assert_eq!(queue.retrying.load(Ordering::Relaxed), 1);
        assert_eq!(queue.known.lock().unwrap().len(), 1);
        assert!(queue.pending.lock().unwrap().is_empty());
        fs::remove_file(&queue.directory).unwrap();
        let saved = single(&queue);
        queue.wait_for_worker();
        assert_eq!(queue.retrying.load(Ordering::Relaxed), 0);
        drop(queue);
        let reopened = tmp.queue();
        assert_eq!(single(&reopened), saved);
        assert_eq!(reopened.pending.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn retry_reserves_first_event_until_durable_and_deduplicates_after_restart() {
        let tmp = Temp::new();
        let mut queue = tmp.queue();
        queue.capacity = 1;
        let mut wal = tmp.wal();
        let bad = capture(&mut wal, BAD);
        fs::write(&queue.directory, b"ENOTDIR").unwrap();
        reject(&queue, &bad);
        queue.wait_for_worker();
        let id = queue.known.lock().unwrap().first().unwrap().clone();
        let sink = Sink::default();
        assert_eq!(queue.publish_pending(&sink).await.unwrap(), 0);
        reject(&queue, &bad);
        reject(&queue, &capture(&mut wal, ACCOUNT));
        queue.wait_for_worker();
        assert_eq!(queue.dropped.load(Ordering::Relaxed), 1);
        fs::remove_file(&queue.directory).unwrap();
        let path = single(&queue);
        assert_eq!(path.file_stem().unwrap(), id.as_str());
        let bytes = fs::read(&path).unwrap();
        reject(&queue, &bad);
        queue.wait_for_worker();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        drop(queue);

        let reopened = tmp.queue();
        reject(&reopened, &bad);
        reopened.wait_for_worker();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(reopened.publish_pending(&sink).await.unwrap(), 1);
        drop(reopened);
        let acknowledged = tmp.queue();
        reject(&acknowledged, &bad);
        acknowledged.wait_for_worker();
        assert_eq!(acknowledged.publish_pending(&sink).await.unwrap(), 0);
        let sent = sink.attempts.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, format!("{CHAIN}/{id}"));
    }

    #[tokio::test]
    async fn shutdown_counts_only_unpersisted_events_and_wal_can_replay_them() {
        let tmp = Temp::new();
        let mut wal = tmp.wal();
        let queue = Arc::new(tmp.queue());
        let dropped = queue.dropped.clone();
        fs::write(&queue.directory, b"ENOTDIR").unwrap();
        let first = capture(&mut wal, BAD);
        reject(&queue, &first);
        reject(&queue, &first);
        reject(&queue, &capture(&mut wal, ACCOUNT));
        queue.wait_for_worker();
        let ids = queue.known.lock().unwrap().clone();
        assert_eq!(ids.len(), 2);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        let queues = std::collections::BTreeMap::from([(CHAIN.into(), queue.clone())]);
        let (stop, receiver) = tokio::sync::watch::channel(false);
        tokio::time::timeout(
            Duration::from_secs(2),
            super::run_worker(
                &queues,
                receiver,
                || -> Result<Sink> { panic!("no durable events") },
                |chain, counts| {
                    assert_eq!(chain, CHAIN);
                    assert_eq!(counts.retrying, 2);
                    assert_eq!(counts.dropped, 0);
                    stop.send_replace(true);
                },
            ),
        )
        .await
        .unwrap();
        drop(queues);
        drop(queue);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        fs::remove_file(tmp.path().with_extension("decoder")).unwrap();
        let reopened = tmp.queue();
        assert!(reopened.known.lock().unwrap().is_empty());
        wal.replay_from(&WalCursor::start(), |record| {
            reject(&reopened, &record);
            Ok(())
        })
        .unwrap();
        reopened.wait_for_worker();
        assert_eq!(*reopened.known.lock().unwrap(), ids);
        assert_eq!(reopened.pending.lock().unwrap().len(), 2);
    }

    #[test]
    fn failed_rename_does_not_accumulate_temporary_files() {
        let tmp = Temp::new();
        let directory = tmp.path().with_extension("decoder");
        fs::create_dir_all(directory.join("event.json")).unwrap();
        let block = std::sync::atomic::AtomicBool::new(false);
        for _ in 0..3 {
            assert!(super::persist_file(&directory, "event", b"{}", &block).is_err());
        }
        assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    }

    #[test]
    fn persistence_backoff_grows_and_stops_on_success() {
        use std::{sync::mpsc, time::Instant};
        let tmp = Temp::new();
        let queue = tmp.queue();
        reject(&queue, &capture(&mut tmp.wal(), BAD));
        queue.wait_for_worker();
        let entry = queue.pending.lock().unwrap().values().next().unwrap().clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let (stamp, stamps) = mpsc::channel();
        let join = std::thread::spawn(move || {
            let retrying = AtomicU64::new(0);
            let dropped = AtomicU64::new(0);
            let attempts = AtomicU64::new(0);
            super::run_persistence(rx, &retrying, &dropped, |_| {
                stamp.send(Instant::now()).unwrap();
                if attempts.fetch_add(1, Ordering::Relaxed) < 2 {
                    return Err(std::io::Error::other("offline"));
                }
                Ok(())
            });
            assert_eq!(retrying.load(Ordering::Relaxed), 0);
            assert_eq!(dropped.load(Ordering::Relaxed), 0);
            assert_eq!(attempts.load(Ordering::Relaxed), 3);
        });
        tx.send(super::Command::Work(super::Work {
            id: entry.event.event_id.clone(),
            entry,
        }))
        .unwrap();
        let next = || stamps.recv_timeout(Duration::from_secs(3)).unwrap();
        let first = next();
        let second = next();
        let third = next();
        assert!(second.duration_since(first) >= super::PERSIST_RETRY);
        assert!(third.duration_since(second) >= super::PERSIST_RETRY * 2);
        drop(tx);
        join.join().unwrap();
    }

    #[test]
    fn corrupt_record_is_quarantined_and_write_failure_preserves_projection_error() {
        let tmp = Temp::new();
        let mut wal = tmp.wal();
        let queue = tmp.queue();
        let first = capture(&mut wal, BAD);
        reject(&queue, &first);
        let file = single(&queue);
        fs::write(&file, b"{").unwrap();
        drop(queue);
        let reopened = tmp.queue();
        assert!(file.with_extension("corrupt").exists());
        reject(&reopened, &first);
        assert_eq!(single(&reopened), file);
        // A file in place of the directory also forces ENOTDIR when run as root.
        fs::rename(&reopened.directory, tmp.0.join("previous")).unwrap();
        fs::write(&reopened.directory, b"not a directory").unwrap();
        reject(&reopened, &capture(&mut wal, ACCOUNT));
        assert_eq!(fs::read(&reopened.directory).unwrap(), b"not a directory");
    }

    #[tokio::test]
    async fn shutdown_interrupts_pending_delivery_and_keeps_the_record() {
        struct Stalled(tokio::sync::watch::Sender<bool>);
        impl DecoderPublisher for Stalled {
            async fn publish(&self, _: &str, _: &[u8]) -> Result<()> {
                self.0.send_replace(true);
                std::future::pending().await
            }
        }
        let tmp = Temp::new();
        let queue = Arc::new(tmp.queue());
        reject(&queue, &capture(&mut tmp.wal(), BAD));
        let _ = single(&queue);
        let queues = std::collections::BTreeMap::from([(CHAIN.into(), queue.clone())]);
        let (stop, receiver) = tokio::sync::watch::channel(false);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            super::run_worker(
                &queues,
                receiver,
                || Ok(Stalled(stop.clone())),
                |_, _| panic!("shutdown warned"),
            ),
        )
        .await
        .unwrap();
        assert!(*stop.borrow());
        assert_eq!(
            tmp.queue().publish_pending(&Sink::default()).await.unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn persistent_publish_failure_leaves_readiness_and_projection_unchanged() {
        let tmp = Temp::new();
        let mut cfg =
            xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
        cfg.config.state.path = tmp.0.join("state").to_string_lossy().into_owned();
        let snapshot = crate::owner_baseline::snapshot(now_ms());
        let source = Arc::new(move |_: &xone_config::Chain| Ok(snapshot.clone()));
        let mut parser = Parser::with_source(cfg, Some(source)).unwrap();
        let queue = Arc::new(tmp.queue());
        Arc::make_mut(&mut parser.decoder_failures).insert(CHAIN.into(), queue.clone());
        parser.start().await.unwrap();
        assert!(parser.decoder_test_ready().await);
        let mut wal = tmp.wal();
        let bad = capture(&mut wal, BAD);
        reject(&queue, &bad);
        let original = single(&queue);
        let sink = Sink {
            offline: true,
            ..Sink::default()
        };
        for _ in 0..3 {
            assert!(queue.publish_pending(&sink).await.is_err());
            let good = capture(&mut wal, PING);
            assert_eq!(
                queue.project(&good, LIMITS).unwrap(),
                project_yellowstone(&good, LIMITS).unwrap()
            );
            assert_eq!(
                queue.project(&bad, LIMITS).unwrap_err().0,
                project_yellowstone(&bad, LIMITS).unwrap_err().0
            );
            assert!(parser.decoder_test_ready().await);
            assert_eq!(single(&queue), original);
        }
        assert_eq!(sink.attempts.lock().unwrap().len(), 3);
        parser.close().await;
    }

    #[test]
    fn disabled_queue_never_creates_a_directory_or_file() {
        let tmp = Temp::new();
        let queue = DecoderFailures::disabled(&tmp.path(), CHAIN);
        let mut wal = tmp.wal();
        let receipt = capture(&mut wal, BAD);
        assert_eq!(
            queue.project(&receipt, LIMITS).unwrap_err().0,
            "STREAM_PROTO_INVALID"
        );
        assert!(!queue.directory.exists());
    }

    #[test]
    fn project_returns_while_persistence_thread_is_blocked() {
        let tmp = Temp::new();
        let queue = tmp.queue();
        let mut wal = tmp.wal();
        queue.test_block_persist.store(true, Ordering::Release);
        let receipt = capture(&mut wal, BAD);
        let error = queue.project(&receipt, LIMITS).unwrap_err();
        assert_eq!(error.0, "STREAM_PROTO_INVALID");
        queue.test_block_persist.store(false, Ordering::Release);
    }

    #[test]
    fn dropped_unsynced_work_is_recovered_by_wal_replay_with_the_same_id() {
        let tmp = Temp::new();
        let mut wal = tmp.wal();
        let first = capture(&mut wal, BAD);
        let sha = hex::encode(Sha256::digest(BAD));
        let offset = frame_payload_offset(CHAIN, &first, &sha).unwrap();
        let expected = envelope(
            CHAIN,
            "solana-localnet",
            "STREAM_PROTO_INVALID",
            &sha,
            None,
            frame_range(first.cursor.sequence, offset, BAD.len()),
            &first.cursor.record_sha256,
        )
        .unwrap()
        .event_id;
        let queue = tmp.queue();
        queue.test_block_persist.store(true, Ordering::Release);
        reject(&queue, &first);
        queue.test_block_persist.store(false, Ordering::Release);
        drop(queue);
        let reopened = tmp.queue();
        wal.replay_from(&WalCursor::start(), |record| {
            reject(&reopened, &record);
            Ok(())
        })
        .unwrap();
        let file = single(&reopened);
        let value: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(value["event"]["event_id"], expected);
    }

    #[test]
    fn sent_marker_pruning_keeps_the_newest_target_count() {
        let tmp = Temp::new();
        let sent = tmp.0.join("sent");
        fs::create_dir_all(&sent).unwrap();
        for i in 0..5 {
            fs::write(sent.join(format!("{i:02}")), b"").unwrap();
        }
        let count = std::sync::atomic::AtomicUsize::new(99);
        prune_sent(&sent, &count, 4, 3);
        assert_eq!(count.load(Ordering::Relaxed), 3);
        assert_eq!(fs::read_dir(sent).unwrap().count(), 3);
    }

    #[test]
    fn duplicate_ack_does_not_inflate_sent_count() {
        let tmp = Temp::new();
        let queue = tmp.queue();
        fs::create_dir_all(queue.directory.join("sent")).unwrap();
        queue.acknowledge("same").unwrap();
        let first = queue.sent_count.load(Ordering::Relaxed);
        queue.acknowledge("same").unwrap();
        assert_eq!(queue.sent_count.load(Ordering::Relaxed), first);
    }

    #[test]
    fn stale_temp_file_is_removed_on_reopen_and_same_id_can_persist() {
        let tmp = Temp::new();
        let wal_path = tmp.path();
        fs::create_dir_all(wal_path.with_extension("decoder")).unwrap();
        let stale = wal_path.with_extension("decoder").join(".event.tmp-0");
        fs::write(&stale, b"partial").unwrap();
        let queue = tmp.queue();
        assert!(!stale.exists());
        let mut wal = tmp.wal();
        reject(&queue, &capture(&mut wal, BAD));
        assert_eq!(pending(&queue).len(), 1);
    }
}
