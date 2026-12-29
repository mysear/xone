use crate::block_commit::{self, Decision};
use crate::rpc::baseline_selection::Selection;
use crate::session::Writer;
use crate::source_wal::{configured_wal, Recorder, SourceWal};
use crate::{rpc::Rpc, store::Store};
use axum::{
    extract::{Path, Query, State},
    http::{header::CONTENT_TYPE, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};
#[cfg(test)]
use std::{future::Future, pin::Pin};
use xone_config::{Chain, ConfigSnapshot};
use xone_control::Postgres;
use xone_domain::{err, BlockRef, Gap, HistoryGapArchiveRef, Result, Snapshot, SnapshotRef};
use xone_kafka_transport::Unit;
use xone_observability::{now_ms, Logger};
#[path = "pipeline_trace.rs"]
mod pipeline_trace;
#[path = "normal_stream.rs"]
mod normal_stream;
#[path = "bank_wait.rs"]
mod bank_wait;
#[path = "scope_prewarm.rs"]
mod scope_prewarm;
pub use normal_stream::{StreamEvidence, StreamStatus};
#[path = "catalog_discovery.rs"]
mod catalog_discovery;
pub use catalog_discovery::verify_discovery_export;
pub(crate) use catalog_discovery::history_targets;
#[path = "scope_transition.rs"]
pub(crate) mod scope_transition;
#[path = "service_checkpoint.rs"]
mod checkpoint;
#[path = "service_scope_runtime.rs"]
mod scope_runtime;
use scope_runtime::ScopeMaterial;
#[path = "service_standby.rs"]
pub(crate) mod standby;
#[path = "service_startup.rs"]
mod startup_isolation;
#[path = "service_state_control.rs"]
mod state_control;
#[path = "scope_timing.rs"]
mod scope_timing;

#[path = "service_chain_workers.rs"]
mod chain_workers;

pub type SnapshotSource = Arc<dyn Fn(&Chain) -> Result<Snapshot> + Send + Sync>;
#[cfg(test)]
type PublishTestGate = Arc<dyn Fn(&'static str) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;
const MAX_HISTORY_GAP_ARCHIVE_BYTES: usize = 8 << 20;

#[derive(Clone, Copy)]
struct BaselineDeadline {
    rpc: tokio::time::Instant,
    attempt: Option<tokio::time::Instant>,
}

impl BaselineDeadline {
    fn new(rpc_ms: u64, attempt_ms: Option<u64>) -> Self {
        let now = tokio::time::Instant::now();
        Self {
            rpc: now + Duration::from_millis(rpc_ms),
            attempt: attempt_ms.map(|ms| now + Duration::from_millis(ms)),
        }
    }

    fn rpc_deadline(self) -> tokio::time::Instant {
        self.attempt.map_or(self.rpc, |end| end.min(self.rpc))
    }

    fn rpc_timeout(self) -> xone_domain::Error {
        if self.attempt.is_some_and(|end| end <= self.rpc) {
            err("BASELINE_ATTEMPT_BUDGET_EXCEEDED")
        } else {
            err("BASELINE_DEADLINE")
        }
    }

    fn check_attempt(self) -> Result<()> {
        if self.attempt.is_some_and(|end| tokio::time::Instant::now() >= end) {
            return Err(err("BASELINE_ATTEMPT_BUDGET_EXCEEDED"));
        }
        Ok(())
    }
}

fn verify_archive_page(
    page: &crate::store::LedgerPage,
    pin: &crate::store::LedgerPin,
    last: u64,
    topic: &str,
) -> Result<()> {
    if page.pin.as_ref() != Some(pin)
        || page.records.last().map(|record| record.ordinal) != Some(last)
        || page.next_after != (last < pin.ordinal).then_some(last)
        || page
            .records
            .iter()
            .any(|record| record.cursor.topic != topic)
    {
        return Err(err("HISTORY_GAP_ARCHIVE_PAGE_INVALID"));
    }
    Ok(())
}

/// Restore an independently pinned ledger into an offline owner database.
pub fn restore_history_gap_archive(
    config: &ConfigSnapshot,
    chain_key: &str,
    archive_dir: &std::path::Path,
    through: u64,
    sha256: &str,
) -> Result<()> {
    process_history_gap_archive(config, chain_key, archive_dir, through, sha256, ArchiveAction::Restore)
}

/// Verify the retained pages against an existing owner ledger before compaction.
pub fn seal_history_gap_archive(
    config: &ConfigSnapshot,
    chain_key: &str,
    archive_dir: &std::path::Path,
    through: u64,
    sha256: &str,
) -> Result<()> {
    process_history_gap_archive(config, chain_key, archive_dir, through, sha256, ArchiveAction::Seal)
}

enum ArchiveAction {
    Restore,
    Seal,
}

fn process_history_gap_archive(
    config: &ConfigSnapshot,
    chain_key: &str,
    archive_dir: &std::path::Path,
    through: u64,
    sha256: &str,
    action: ArchiveAction,
) -> Result<()> {
    use crate::store::{import_page, seal_archive_page, LedgerPage, LedgerPin};

    if through == 0
        || sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(err("HISTORY_GAP_LEDGER_PIN_INVALID"));
    }
    let chain = config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == chain_key && chain.owner_service == "chain-parser-rust")
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    if config.config.journal.transport != "kafka" {
        return Err(err("HISTORY_GAP_ARCHIVE_KAFKA_REQUIRED"));
    }
    let topic = config
        .config
        .journal
        .kafka
        .topics
        .get(chain_key)
        .ok_or_else(|| err("KAFKA_TOPIC_CONFIG"))?;
    if !archive_dir.is_dir() {
        return Err(err("HISTORY_GAP_ARCHIVE_DIRECTORY"));
    }
    let state = config
        .resolve(&config.config.state.path)
        .join(chain.key.replace(':', "-"));
    let mut store = Store::open(&state, &chain.owner_service, chain.assignment_version)?;
    let pin = LedgerPin {
        ordinal: through,
        sha256: sha256.into(),
    };
    let mut last = through;
    loop {
        let path = archive_dir.join(format!("page-{last:020}.json"));
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            err(if error.kind() == std::io::ErrorKind::NotFound {
                "HISTORY_GAP_ARCHIVE_PAGE_MISSING"
            } else {
                "HISTORY_GAP_ARCHIVE_PAGE_READ"
            })
        })?;
        if !metadata.is_file() {
            return Err(err("HISTORY_GAP_ARCHIVE_PAGE_FILE"));
        }
        let page: LedgerPage =
            crate::bank_manifest::read_bounded(&path, MAX_HISTORY_GAP_ARCHIVE_BYTES)
                .map_err(|_| err("HISTORY_GAP_ARCHIVE_PAGE_INVALID"))?;
        verify_archive_page(&page, &pin, last, topic)?;
        let imported = match action {
            ArchiveAction::Restore => import_page(&mut store, chain_key, &pin, &page.records)?,
            ArchiveAction::Seal => seal_archive_page(&mut store, chain_key, &pin, &page.records)?,
        };
        let Some(next) = imported.next_through else {
            return Ok(());
        };
        if next.ordinal == 0 || next.ordinal >= last {
            return Err(err("HISTORY_GAP_ARCHIVE_PAGE_INVALID"));
        }
        last = next.ordinal;
    }
}

#[derive(Clone)]
pub struct Parser {
    scope_timing: Arc<scope_timing::Timings>,
    checkpoint_task: Arc<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    checkpoint_metrics: Arc<checkpoint::Metrics>,
    checkpoint_gate: Arc<tokio::sync::Mutex<()>>,
    archived_bank_reads: Arc<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    history_gap_reads: Arc<tokio::sync::Semaphore>,
    ingest_refs: Arc<BTreeMap<String, Mutex<BTreeSet<String>>>>,
    certified: Arc<Mutex<BTreeMap<String, ScopeMaterial>>>,
    stream_statuses: Arc<BTreeMap<String, Mutex<StreamStatus>>>,
    bank_signals: Arc<BTreeMap<String, tokio::sync::watch::Sender<u64>>>,
    head_paths: Arc<Mutex<BTreeMap<String, bank_wait::VerifiedPath>>>,
    stream_stop: tokio::sync::watch::Sender<bool>,
    stream_tasks: Arc<tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    chain_actors: Arc<BTreeMap<String, Arc<tokio::sync::Mutex<()>>>>,
    workers: Arc<Mutex<Vec<chain_workers::Worker>>>,
    pending_starts: Arc<Mutex<BTreeMap<String, String>>>,
    standby: Arc<BTreeMap<String, tokio::sync::watch::Sender<()>>>,
    started: Arc<std::sync::atomic::AtomicBool>,
    control: Arc<tokio::sync::OnceCell<Postgres>>,
    writers: Arc<BTreeMap<String, tokio::sync::Mutex<Option<Writer>>>>,
    pub config: Arc<ConfigSnapshot>,
    pub logger: Logger,
    stores: Arc<BTreeMap<String, Arc<Mutex<Store>>>>,
    rpc: Rpc,
    baseline_selections: Arc<BTreeMap<String, Selection>>,
    baseline_failures: Arc<Mutex<BTreeMap<String, Value>>>,
    history: Arc<crate::history_runtime::HistoryRuntime>,
    source_wals: Arc<BTreeMap<String, Recorder>>,
    pub(crate) decoder_failures: Arc<BTreeMap<String, Arc<crate::decoder_failures::DecoderFailures>>>,
    source: Option<SnapshotSource>,
    #[cfg(test)]
    publish_test_gate: Arc<Mutex<Option<PublishTestGate>>>,
}
impl Parser {
    pub fn new(config: ConfigSnapshot) -> Result<Self> {
        Self::with_source(config, None)
    }
    pub fn with_source(config: ConfigSnapshot, source: Option<SnapshotSource>) -> Result<Self> {
        let constructed_at = std::time::Instant::now();
        if source.is_none() && config.config.journal.transport == "kafka" && !config.config.yellowstone.is_empty() {
            xone_kafka_transport::decoder::validate_topics(&config.config.journal.kafka.topics)?;
        }
        config.config.validate("chain-parser-rust")?;
        if config.config.service.role != "online" {
            return Err(err("ANALYTICS_ROLE_NOT_ENABLED"));
        }
        let standby = if source.is_none() && config.config.journal.transport == "kafka" {
            config
                .config
                .chains
                .iter()
                .map(|chain| (chain.key.clone(), tokio::sync::watch::channel(()).0))
                .collect()
        } else {
            BTreeMap::new()
        };
        let mut stores = BTreeMap::new();
        for chain in &config.config.chains {
            stores.insert(
                chain.key.clone(),
                Arc::new(Mutex::new(Store::open(
                    &config
                        .resolve(&config.config.state.path)
                        .join(chain.key.replace(':', "-")),
                    &chain.owner_service,
                    chain.assignment_version,
                )?)),
            );
        }
        let mut source_wals = BTreeMap::new();
        let mut decoder_failures = BTreeMap::new();
        let mut baseline_selections = BTreeMap::new();
        if source.is_none() {
            for chain in &config.config.chains {
                if config.config.yellowstone.contains_key(&chain.key) {
                    let path = crate::wal_segments::configured_wal_path(&config, &chain.key);
                    let queue = if config.config.journal.transport == "kafka" {
                        crate::decoder_failures::DecoderFailures::new(&path, &chain.key)
                    } else {
                        crate::decoder_failures::DecoderFailures::disabled(&path, &chain.key)
                    };
                    decoder_failures.insert(chain.key.clone(), Arc::new(queue));
                    continue;
                }
                if chain.baseline_attempt_budget_ms.is_some() && chain.rpc_urls.len() > 1 {
                    baseline_selections.insert(chain.key.clone(), Selection::new(chain)?);
                }
                let (path, limits) = configured_wal(&config, &chain.key);
                let wal = SourceWal::open(&path, &chain.key, limits)?;
                source_wals.insert(chain.key.clone(), Recorder::new(wal));
            }
        }
        let logger = Logger::new(&config);
        let http = crate::rpc::build_client(Duration::from_millis(
            config.config.journal.request_timeout_ms,
        ))?;
        let max_bytes = config.config.journal.max_payload_bytes;
        let writers = config
            .config
            .chains
            .iter()
            .map(|c| (c.key.clone(), tokio::sync::Mutex::new(None)))
            .collect();
        let (stream_stop, _) = tokio::sync::watch::channel(false);
        let stores = Arc::new(stores);
        let rpc = Rpc { http, max_bytes };
        let history = crate::history_runtime::HistoryRuntime::new(&config, &stores)?;
        Ok(Self {
            checkpoint_task: Arc::new(tokio::sync::Mutex::new(None)),
            checkpoint_metrics: Arc::new(checkpoint::Metrics::new(stores.keys().cloned())),
            checkpoint_gate: Arc::new(tokio::sync::Mutex::new(())),
            archived_bank_reads: Arc::new(
                config.config.yellowstone.keys()
                    .map(|key| (key.clone(), Arc::new(tokio::sync::Mutex::new(()))))
                    .collect(),
            ),
            history_gap_reads: Arc::new(tokio::sync::Semaphore::new(4)),
            ingest_refs: Arc::new(
                config
                    .config
                    .chains
                    .iter()
                    .map(|chain| (chain.key.clone(), Mutex::new(BTreeSet::new())))
                    .collect(),
            ),
            certified: Arc::new(Mutex::new(BTreeMap::new())),
            head_paths: Arc::new(Mutex::new(BTreeMap::new())),
            bank_signals: Arc::new(
                config.config.yellowstone.keys()
                    .map(|key| (key.clone(), tokio::sync::watch::channel(0).0))
                    .collect(),
            ),
            stream_statuses: Arc::new(
                config
                    .config
                    .yellowstone
                    .keys()
                    .map(|key| (key.clone(), Mutex::new(StreamStatus::default())))
                    .collect(),
            ),
            stream_stop,
            stream_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            chain_actors: Arc::new(
                config
                    .config
                    .chains
                    .iter()
                    .map(|chain| (chain.key.clone(), Arc::new(tokio::sync::Mutex::new(()))))
                    .collect(),
            ),
            workers: Arc::new(Mutex::new(Vec::new())),
            pending_starts: Arc::new(Mutex::new(BTreeMap::new())),
            standby: Arc::new(standby),
            started: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            scope_timing: Arc::new(scope_timing::Timings::new(constructed_at, &config, source.is_none())),
            control: Arc::new(tokio::sync::OnceCell::new()),
            writers: Arc::new(writers),
            config: Arc::new(config),
            logger,
            stores,
            rpc,
            baseline_selections: Arc::new(baseline_selections),
            baseline_failures: Arc::default(),
            history,
            source_wals: Arc::new(source_wals),
            decoder_failures: Arc::new(decoder_failures),
            source,
            #[cfg(test)]
            publish_test_gate: Arc::new(Mutex::new(None)),
        })
    }
    #[cfg(test)]
    pub(crate) async fn await_publish_test_gate(&self, stage: &'static str) {
        let gate = self
            .publish_test_gate
            .lock()
            .ok()
            .and_then(|gate| gate.clone());
        if let Some(gate) = gate {
            gate(stage).await;
        }
    }
    pub async fn start(&self) -> Result<()> {
        // The worker registry and startup result belong to the parser even if
        // the caller drops its waiter after a writer transaction was prepared.
        let parser = self.clone();
        tokio::spawn(async move { parser.start_owned().await })
            .await
            .map_err(|_| err("PARSER_START_TASK"))?
    }
    async fn start_owned(&self) -> Result<()> {
        let _lifecycle = self.lifecycle.lock().await;
        self.check_startup_open()?;
        if self.started.load(Ordering::Acquire) {
            return Err(err("PARSER_ALREADY_STARTED_OR_CLOSED"));
        }
        if self.config.config.journal.transport == "kafka" {
            let secret = self.config.control_secret_path();
            let dir = secret.parent().ok_or_else(|| err("CONFIG_PATH"))?;
            self.control
                .get_or_try_init(|| {
                    Postgres::open(
                        &self.config.control_dsn,
                        self.config.config.control.allow_plaintext_development,
                        dir,
                    )
                })
                .await?;
        }
        if let Err(error) = self.start_chain_workers().await {
            self.drain_chain_workers().await;
            return Err(error);
        }
        self.check_startup_open()?;
        self.started.store(true, Ordering::Release);
        if self.config.config.journal.transport == "kafka" && !self.decoder_failures.is_empty() {
            let task = crate::decoder_failures::start(
                self.decoder_failures.clone(), self.config.clone(), self.logger.clone(),
                self.stream_stop.subscribe(),
            );
            self.stream_tasks.lock().await.push(task);
        }
        self.history.start(self.stream_stop.subscribe()).await;
        if self.control.get().is_some() {
            self.start_history_gap_indexer().await;
        }
        self.start_checkpoint_worker().await;
        self.check_startup_open()?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn decoder_test_ready(&self) -> bool {
        ready(State(self.clone())).await.into_response().status() == StatusCode::OK
    }

    async fn start_history_gap_indexer(&self) {
        let stores = self.stores.clone();
        let logger = self.logger.clone();
        let mut stop = self.stream_stop.subscribe();
        let task = tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_millis(200));
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut last_errors = BTreeMap::new();
            while !*stop.borrow() {
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = ticks.tick() => {}
                }
                let stores = stores.clone();
                let results = tokio::task::spawn_blocking(move || {
                    stores.iter().filter_map(|(chain, store)| {
                        let result = match store.try_lock() {
                            Ok(mut store) => crate::store::index_pending(&mut store, chain),
                            Err(std::sync::TryLockError::WouldBlock) => return None,
                            Err(std::sync::TryLockError::Poisoned(_)) => Err(err("STATE_LOCK_POISONED")),
                        };
                        Some((chain.clone(), result))
                    }).collect::<Vec<_>>()
                }).await;
                let Ok(results) = results else {
                    logger.event("error", "history_gap_index_worker_failed", json!({}));
                    return;
                };
                for (chain, result) in results {
                    match result {
                        Ok(_) => { last_errors.remove(&chain); }
                        Err(error) if last_errors.get(&chain) != Some(&error.0) => {
                            logger.event("warn", "history_gap_index_failed", json!({"chain_key":chain,"error_code":error.0}));
                            last_errors.insert(chain, error.0);
                        }
                        Err(_) => {}
                    }
                }
            }
        });
        self.stream_tasks.lock().await.push(task);
    }

    async fn recover_revocation(&self, chain: &Chain) -> Result<()> {
        self.recover_prepared_owner(chain, true).await
    }

    async fn recover_prepared_owner(&self, chain: &Chain, revocation_only: bool) -> Result<()> {
        {
            let store = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            crate::store::check_import_ready(&store, &chain.key)?;
        }
        if !revocation_only && self.control.get().is_none() {
            return self.reconcile_local_scope(chain);
        }
        let (previous, pending) = {
            let mut store = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if !revocation_only && store.is_uncertain() {
                store.reopen()?;
            }
            let pending = store.prepared()?;
            let Some(unit) = pending else {
                return Ok(());
            };
            if revocation_only && unit.kind != "ONLINE_SCOPE_REVOKED" {
                return Ok(());
            }
            store.suspend();
            let previous = store.previous().unwrap_or_else(|| {
                let mut reference = unit.snapshot.reference.clone();
                reference.writer_epoch = 0;
                reference.online_generation = 0;
                reference.journal_seq = 0;
                reference
            });
            (previous, unit)
        };
        let Some(pg) = self.control.get() else {
            return Err(err("REVOCATION_CONTROL_REQUIRED"));
        };
        let mut writer = self.writers[&chain.key].lock().await;
        if let Some(old) = writer.as_mut() {
            old.close(pg, &self.config).await;
        }
        *writer = None;
        let (opened, recovery) = Writer::open(
            pg,
            &self.config,
            chain,
            Some(previous),
            Some(pending),
            None,
            self.standby_takeover(&chain.key),
        )
        .await?;
        *writer = Some(
            self.reconcile_opened_writer(pg, chain, opened, recovery)
                .await?,
        );
        self.logger.event(
            "warn",
            if revocation_only { "scope_revocation_reconciled" } else { "stream_owner_reconciled" },
            json!({"chain_key":chain.key}),
        );
        Ok(())
    }
    pub async fn reanchor(&self, chain: &Chain, startup: bool) -> Result<()> {
        // A caller may narrow the RPC provider set or request a shorter
        // attempt. Its copy of the chain cannot lift the owner's deadline.
        let configured = self
            .config
            .config
            .chains
            .iter()
            .find(|item| item.key == chain.key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        if let Some(ms) = chain.baseline_attempt_budget_ms {
            if !(1..=xone_config::MAX_BASELINE_ATTEMPT_BUDGET_MS).contains(&ms) {
                return Err(err("CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID"));
            }
        }
        let gate = self
            .chain_actors
            .get(&chain.key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let actor = gate.clone().lock_owned().await;
        let parser = self.clone();
        let mut chain = chain.clone();
        if let Some(limit) = configured.baseline_attempt_budget_ms {
            let requested = chain.baseline_attempt_budget_ms.unwrap_or(limit);
            chain.baseline_attempt_budget_ms = Some(requested.min(limit));
        }
        spawn_owned_scope_recovery(actor, async move {
            parser.reanchor_locked(&chain, startup).await
        })
        .await
        .map_err(|_| err("PARSER_REANCHOR_TASK"))?
        .map(drop)
    }
    async fn reanchor_locked(&self, chain: &Chain, startup: bool) -> Result<()> {
        let mut failed_pool = None;
        let mut trace = pipeline_trace::Attempt::new("baseline");
        let result = self
            .recover_baseline(chain, startup, &mut failed_pool, &mut trace)
            .await;
        match &result {
            Ok(()) => trace.complete(self, &chain.key, true),
            Err(error) => trace.failure(self, &chain.key, &error.0),
        }
        if self.source_wals.contains_key(&chain.key) {
            let report = result.as_ref().err().map(|error| {
                let configured = self
                    .config
                    .config
                    .chains
                    .iter()
                    .find(|c| c.key == chain.key);
                rpc_failure_report(configured, chain, failed_pool, &error.0)
            });
            // The chain actor serializes attempts. A failed publication must
            // replace the old reason, not look like a successful recovery.
            let mut failures = self
                .baseline_failures
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(report) = report {
                failures.insert(chain.key.clone(), report);
            } else {
                failures.remove(&chain.key);
            }
        }
        result
    }

    async fn recover_baseline(
        &self,
        chain: &Chain,
        startup: bool,
        failed_pool: &mut Option<usize>,
        trace: &mut pipeline_trace::Attempt,
    ) -> Result<()> {
        self.check_startup_open()?;
        if self.source.is_none() && self.config.config.yellowstone.contains_key(&chain.key) {
            return Err(err("STREAM_RECOVERY_OWNS_CHAIN"));
        }
        let uncertain = self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .is_uncertain();
        if uncertain {
            if let Some(pg) = self.control.get() {
                let old_writer = self.writers[&chain.key].lock().await.take();
                if let Some(mut old) = old_writer {
                    old.close(pg, &self.config).await;
                }
            }
            self.check_startup_open()?;
            if let Err(error) = self.recover_prepared_owner(chain, false).await {
                // Reopening clears uncertainty before resolving the durable
                // prepare. Keep that recovery mandatory on the next attempt.
                if let Ok(mut store) = self.stores[&chain.key].lock() {
                    store.mark_uncertain();
                }
                return Err(error);
            }
        } else {
            self.recover_revocation(chain).await?;
        }
        let mut previous = self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .previous()
            .map(|reference| reference.block);
        let finalized = chain.confirmation_tag == "finalized";
        let authority = self
            .control
            .get()
            .filter(|_| finalized && self.source.is_none());
        if authority.is_some() {
            let writer = self.writers[&chain.key].lock().await;
            previous =
                finalized_rpc_floor(previous, writer.as_ref().and_then(Writer::committed_floor))?;
        }
        // Finish durable recovery before starting a fresh source attempt.
        let deadline = BaselineDeadline::new(
            self.config.config.journal.request_timeout_ms,
            chain.baseline_attempt_budget_ms,
        );
        let mut snapshot: Snapshot = if let Some(source) = &self.source {
            source(chain)?
        } else {
            self.select_rpc_baseline(
                chain,
                previous.as_ref().filter(|_| finalized),
                deadline,
                failed_pool,
            )
            .await?
        };
        trace.baseline(&snapshot.reference.block, previous.as_ref());
        self.check_startup_open()?;
        deadline.check_attempt()?;
        snapshot.validate(&chain.owner_service, chain.assignment_version)?;
        if snapshot.reference.block.chain_key != chain.key {
            return Err(err("BASELINE_WRONG_CHAIN"));
        }
        self.check_rpc_baseline(&snapshot, previous.as_ref().filter(|_| finalized), None)?;
        deadline.check_attempt()?;
        if let Some(pg) = authority {
            let confirmation = self.confirm_rpc_takeover_anchor(
                pg,
                chain,
                &mut previous,
                &mut snapshot,
                deadline,
                failed_pool,
            )
            .await;
            trace.baseline(&snapshot.reference.block, previous.as_ref());
            confirmation?;
        }
        // A new finalized snapshot does not establish the history between old anchors.
        // Reconciliation can commit a prepared snapshot with additional durable gaps.
        let (mut known_gaps, known_archive) = if finalized {
            self.finalized_rpc_history_prefix(chain, previous.as_ref(), authority.is_some())
                .await?
        } else {
            (Vec::new(), None)
        };
        known_gaps.append(&mut snapshot.history_gaps);
        snapshot.history_gaps = known_gaps;
        if finalized {
            snapshot.history_gap_archive = known_archive;
        }
        if let Some(old) = &previous {
            let slot = snapshot.reference.block.number_or_slot;
            if slot > old.number_or_slot.saturating_add(1) {
                // A steady finalized RPC refresh rechecks the previous anchor.
                let reason = if !startup && self.source.is_none() && finalized {
                    "FINALIZED_RPC_HISTORY_GAP"
                } else {
                    "HEAD_FIRST_HISTORY_DECOUPLED"
                };
                snapshot.history_gaps.push(Gap {
                    from: old.number_or_slot + 1,
                    to: slot - 1,
                    reason: reason.into(),
                });
            }
        }
        // Late synchronous decoding or history checks cannot admit a snapshot.
        // Once admitted, never drop a commit future on an acquisition timeout.
        deadline.check_attempt()?;
        self.commit_snapshot(chain, snapshot, startup, None).await?;
        self.observe_published_scope(&chain.key);
        Ok(())
    }

    async fn finalized_rpc_history_prefix(
        &self,
        chain: &Chain,
        previous: Option<&BlockRef>,
        use_journal: bool,
    ) -> Result<(Vec<Gap>, Option<HistoryGapArchiveRef>)> {
        let Some(previous) = previous else {
            return Ok((Vec::new(), None));
        };
        let journal_floor = if use_journal {
            let writer = self.writers[&chain.key].lock().await;
            let writer = writer.as_ref();
            let floor = writer
                .and_then(Writer::committed_floor)
                .filter(|floor| floor.block == *previous);
            if let Some((_, gaps, archive)) =
                floor.and(writer.and_then(Writer::committed_floor_evidence))
            {
                return Ok((
                    finalized_history_prefix(gaps, previous.number_or_slot),
                    archive.cloned(),
                ));
            }
            floor.cloned()
        } else {
            None
        };

        let store = self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        let local_matches = store.previous().is_some_and(|local| {
            local.block == *previous && journal_floor.as_ref().is_none_or(|floor| &local == floor)
        });
        if !local_matches {
            return Ok((Vec::new(), None));
        }
        Ok((
            finalized_history_prefix(store.previous_history_gaps(), previous.number_or_slot),
            store.previous_history_gap_archive().cloned(),
        ))
    }

    fn check_rpc_baseline(
        &self,
        snapshot: &Snapshot,
        previous: Option<&BlockRef>,
        parent_slot: Option<u64>,
    ) -> Result<()> {
        if let Some(previous) = previous {
            let block = &snapshot.reference.block;
            check_finalized_rpc_position(block, previous)?;
            if block.number_or_slot > previous.number_or_slot
                && parent_slot.is_some_and(|parent| {
                    parent < previous.number_or_slot
                        || (parent == previous.number_or_slot && block.parent_hash != previous.hash)
                })
            {
                return Err(err("FINALIZED_BASELINE_PARENT_CONFLICT"));
            }
        }
        if snapshot.pools.is_empty() {
            return Err(err("EMPTY_POOL_SCOPE"));
        }
        let timestamp = snapshot.reference.block.timestamp_ms;
        let now = now_ms();
        let limit = self
            .config
            .config
            .baseline_age_ms(&snapshot.reference.block.chain_key);
        if timestamp > now.saturating_add(30_000) || now.saturating_sub(timestamp) > limit {
            return Err(err("BASELINE_TOO_OLD"));
        }
        Ok(())
    }

    async fn select_rpc_baseline(
        &self,
        chain: &Chain,
        previous: Option<&BlockRef>,
        budget: BaselineDeadline,
        failed_pool: &mut Option<usize>,
    ) -> Result<Snapshot> {
        let deadline = budget.rpc_deadline();
        let mut stop = self.stream_stop.subscribe();
        tokio::select! {
            biased;
            _ = stop.wait_for(|closed| *closed) => Err(err("PARSER_ALREADY_STARTED_OR_CLOSED")),
            result = tokio::time::timeout_at(
                deadline,
                self.rpc.select_current_baseline(
                    chain,
                    self.source_wals.get(&chain.key),
                    previous,
                    Some(deadline),
                    self.baseline_selections.get(&chain.key),
                    failed_pool,
                    |snapshot, parent| self.check_rpc_baseline(snapshot, previous, parent),
                ),
            ) => result.map_err(|_| budget.rpc_timeout())?,
        }
    }

    async fn open_snapshot_writer(
        &self,
        pg: &Postgres,
        chain: &Chain,
    ) -> Result<Writer> {
        let (previous, pending, archived_gap_floor) = {
            let store = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            (
                store.previous(),
                store.prepared()?,
                crate::store::restored_floor(&store, &chain.key)?,
            )
        };
        let (opened, recovery) = Writer::open(
            pg,
            &self.config,
            chain,
            previous,
            pending,
            archived_gap_floor,
            self.standby_takeover(&chain.key),
        )
        .await?;
        self.reconcile_opened_writer(pg, chain, opened, recovery)
            .await
    }

    // Normal native capture holds the chain actor through this guard and any
    // subsequent scope change. A Bank with no quotable pools still needs it.
    async fn check_native_bank_floor(
        &self,
        chain: &Chain,
        block: &BlockRef,
        parent: &crate::stream::BankAnchor,
        intermediate_parents: &[crate::stream::BankAnchor],
        verify_evidence: impl FnOnce(&SnapshotRef, &str) -> Result<()>,
    ) -> Result<bool> {
        let Some(pg) = self.control.get() else {
            return Ok(false);
        };
        let mut writer = self.writers[&chain.key].lock().await;
        let opened = writer.is_none();
        if opened {
            *writer = Some(self.open_snapshot_writer(pg, chain).await?);
        }
        let active = writer.as_mut().ok_or_else(|| err("LEASE_NOT_OWNED"))?;
        if std::time::Instant::now() >= active.deadline(&self.config) {
            return Err(err("LEASE_EXPIRED_OR_FENCED"));
        }
        if let Some(floor) = active.committed_floor() {
            normal_stream::check_finalized_bank_position(block, parent, intermediate_parents, &floor.block)?;
            if let Some((source, _, archive)) = active.committed_floor_evidence() {
                if let Some(archive) = archive {
                    self.stores[&chain.key]
                        .lock()
                        .map_err(|_| err("STATE_LOCK_POISONED"))?
                        .check_history_gap_archive(floor, archive)?;
                }
                verify_evidence(floor, source)?;
            } else {
                let local = self.stores[&chain.key]
                    .lock()
                    .map_err(|_| err("STATE_LOCK_POISONED"))?
                    .persisted_snapshot()?;
                if let Some(local) = local.filter(|local| &local.reference == floor) {
                    verify_evidence(floor, &local.source)?;
                }
            }
        }
        active.heartbeat(pg, &self.config).await?;
        if std::time::Instant::now() >= active.deadline(&self.config) {
            return Err(err("LEASE_EXPIRED_OR_FENCED"));
        }
        self.check_startup_open()?;
        Ok(opened)
    }

    async fn confirm_rpc_takeover_anchor(
        &self,
        pg: &Postgres,
        chain: &Chain,
        previous: &mut Option<BlockRef>,
        snapshot: &mut Snapshot,
        deadline: BaselineDeadline,
        failed_pool: &mut Option<usize>,
    ) -> Result<()> {
        let mut writer = self.writers[&chain.key].lock().await;
        if writer.is_some() {
            return Ok(());
        }
        deadline.check_attempt()?;
        let rpc_remaining = deadline.rpc.saturating_duration_since(tokio::time::Instant::now());
        let mut opened = self.open_snapshot_writer(pg, chain).await?;
        let result = async {
            // Writer reconciliation can durably apply prepared records. Charge
            // the elapsed time without cancelling that work or extending the
            // absolute attempt deadline for the second provider selection.
            deadline.check_attempt()?;
            let actual = finalized_rpc_floor(previous.clone(), opened.committed_floor())?;
            if actual != *previous {
                if let Some(floor) = actual
                    .as_ref()
                    .filter(|floor| **floor != snapshot.reference.block)
                {
                    // The first selection ran before Kafka fencing and may have used
                    // an older local anchor. A second selection must prove continuity
                    // against the actual committed tip using the remaining RPC budget.
                    if rpc_remaining.is_zero() {
                        return Err(err("BASELINE_DEADLINE"));
                    }
                    *snapshot = self
                        .select_rpc_baseline(
                            chain,
                            Some(floor),
                            BaselineDeadline {
                                rpc: tokio::time::Instant::now() + rpc_remaining,
                                ..deadline
                            },
                            failed_pool,
                        )
                        .await?;
                }
                *previous = actual;
            }
            self.check_rpc_baseline(snapshot, previous.as_ref(), None)?;
            deadline.check_attempt()?;
            self.check_startup_open()
        }
        .await;
        if let Err(error) = result {
            opened.close(pg, &self.config).await;
            return Err(error);
        }
        *writer = Some(opened);
        Ok(())
    }

    // A true result means the native candidate was reconciled against a
    // different Kafka watermark than the one used to construct its replay.
    fn log_baseline_reason(&self, chain: &Chain, decision: &Decision) {
        if self.config.config.service.solana_block_commits {
            if let Decision::Baseline { reason } = decision {
                self.logger.event("info", "solana_block_baseline", json!({
                    "chain_key": chain.key, "reason": reason,
                }));
            }
        }
    }

    async fn commit_snapshot(
        &self,
        chain: &Chain,
        mut snapshot: Snapshot,
        startup: bool,
        scope: Option<scope_runtime::VerifiedScope>,
    ) -> Result<bool> {
        self.check_startup_open()?;
        let max_history_gaps = if scope.is_some() {
            Some(
                self.config
                    .config
                    .yellowstone
                    .get(&chain.key)
                    .ok_or_else(|| err("SCOPE_STREAM_CONFIG"))?
                    .max_wal_records,
            )
        } else {
            None
        };
        if let Some(limit) = max_history_gaps {
            if self.control.get().is_none() {
                check_stream_history_gap_budget(&snapshot, limit)?;
                self.reconcile_local_scope(chain)?;
            }
        }
        self.validate_stream_publication(chain, &snapshot)?;
        if let Some(pg) = self.control.get() {
            let writer = self
                .writers
                .get(&chain.key)
                .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
            let mut writer = writer.lock().await;
            if writer.is_none() {
                *writer = Some(self.open_snapshot_writer(pg, chain).await?);
            }
            let active = writer.as_mut().ok_or_else(|| err("LEASE_NOT_OWNED"))?;
            let mut reconciled_floor = false;
            if let Some(floor) = active.committed_floor() {
                if let Some((_, _, archive)) = active.committed_floor_evidence() {
                    snapshot.history_gap_archive = archive.cloned();
                }
                if let Some(verified) = &scope {
                    let material = verified.material();
                    let parent = &material.bank.parent;
                    normal_stream::check_finalized_bank_position(
                        &snapshot.reference.block, parent, &material.intermediate_parents, &floor.block,
                    )?;
                    if let Some((source, gaps, _)) = active.committed_floor_evidence() {
                        let local = self.stores[&chain.key]
                            .lock()
                            .map_err(|_| err("STATE_LOCK_POISONED"))?
                            .previous();
                        if local.as_ref() != Some(floor) {
                            normal_stream::reconcile_finalized_bank_floor(
                                &mut snapshot,
                                material,
                                floor,
                                source,
                                gaps,
                            )?;
                            reconciled_floor = true;
                        }
                    }
                } else if chain.confirmation_tag == "finalized" {
                    check_finalized_rpc_position(&snapshot.reference.block, &floor.block)?;
                }
            }
            let canonical_epoch = active
                .lease
                .canonical_epoch
                .max(snapshot.reference.canonical_epoch)
                .max(active.committed_floor().map_or(0, |floor| floor.canonical_epoch));
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .compact_history_gaps(&mut snapshot, active.committed_floor(), canonical_epoch)?;
            if let Some(limit) = max_history_gaps {
                // The old local gaps are provisional until the fenced Kafka
                // floor has had a chance to replace them.
                check_stream_history_gap_budget(&snapshot, limit)?;
            }
            active.heartbeat(pg, &self.config).await?;
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .set_authority_deadline(active.deadline(&self.config));
            let decision = {
                let store = self.stores[&chain.key]
                    .lock()
                    .map_err(|_| err("STATE_LOCK_POISONED"))?;
                let current = store.current_ref();
                if !startup
                    && current.is_some_and(|c| {
                        c.reference.block == snapshot.reference.block && c.pools == snapshot.pools
                    })
                {
                    return Ok(reconciled_floor);
                }
                if scope.is_some() {
                    block_commit::select(
                        self.config.config.service.solana_block_commits, startup, active.block_head(),
                        store.previous().as_ref(), current, &snapshot,
                    )
                } else {
                    Decision::Baseline { reason: "scope_required" }
                }
            };
            self.log_baseline_reason(chain, &decision);
            match &decision {
                Decision::Block { predecessor } => active.stamp_block(&self.config, predecessor, &mut snapshot)?,
                Decision::Baseline { .. } => active.baseline(pg, &self.config, &mut snapshot).await?,
            }
            if let Some(material) = scope {
                self.publish_scope_unit(chain, snapshot, material, decision, Some(active)).await?;
                return Ok(reconciled_floor);
            }
            let unit = Unit {
                normalized_facts: None,
                kind: "ONLINE_BASELINE_COMMIT".into(),
                snapshot: snapshot.clone(),
            };
            self.validate_stream_publication(chain, &snapshot)?;
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .prepare(&unit)?;
            let cursor = active.publish(pg, &self.config, unit).await?;
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .apply_prepared(cursor)?;
            self.logger.event("info","baseline_committed",json!({"chain_key":chain.key,"online_generation":snapshot.reference.online_generation,"journal_seq":snapshot.reference.journal_seq,"writer_epoch":snapshot.reference.writer_epoch,"transport":"kafka"}));
            return Ok(false);
        }
        self.validate_stream_publication(chain, &snapshot)?;
        let decision = {
            let store = self
                .stores
                .get(&chain.key)
                .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
            let mut store = store.lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
            let current = store.current_ref();
            if !startup {
                if let Some(current) = current {
                    if current.reference.block.hash == snapshot.reference.block.hash
                        && current.pools == snapshot.pools
                    {
                        return Ok(false);
                    }
                }
            }
            let previous = store.previous();
            let generation = store.scope_generation_floor()?;
            let mut decision = if scope.is_some() {
                block_commit::select(
                    self.config.config.service.solana_block_commits, startup,
                    block_commit::Head {
                        floor: previous.as_ref(),
                        evidence: current.map(block_commit::evidence),
                        takeover: false,
                        lease: None,
                    },
                    previous.as_ref(), current, &snapshot,
                )
            } else {
                Decision::Baseline { reason: "scope_required" }
            };
            if let Decision::Block { predecessor } = &decision {
                // The embedded lease cannot be reissued at the same generation.
                if generation != predecessor.online_generation {
                    decision = Decision::Baseline { reason: "embedded_generation" };
                } else if let Err(error) = store.check_embedded_scope(None) {
                    match error.0.as_str() {
                        "SCOPE_AUTHORITY_CHANGED" | "SCOPE_AUTHORITY_MISSING" => {
                            decision = Decision::Baseline { reason: "embedded_authority" };
                        }
                        _ => return Err(error),
                    }
                }
            }
            if let Decision::Block { predecessor } = &decision {
                block_commit::stamp(&mut snapshot, predecessor)?;
            } else {
                snapshot.reference.online_generation = previous
                    .as_ref()
                    .map_or(0, |r| r.online_generation)
                    .max(generation)
                    .checked_add(1)
                    .ok_or_else(|| err("GENERATION_OVERFLOW"))?;
                snapshot.reference.journal_seq = previous.as_ref().map_or(0, |r| r.journal_seq)
                    .checked_add(1).ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
                snapshot.reference.writer_epoch = previous
                    .as_ref()
                    .map_or(1, |r| r.writer_epoch + u64::from(startup));
                snapshot.reference.canonical_epoch = previous.as_ref().map_or(1, |r| r.canonical_epoch);
                if let Some(old) = &previous {
                    if snapshot.reference.block.number_or_slot == old.block.number_or_slot
                        && snapshot.reference.block.hash != old.block.hash
                    {
                        snapshot.reference.canonical_epoch += 1;
                    }
                }
            }
            if scope.is_none() {
                store.publish_baseline(snapshot.clone())?;
            }
            decision
        };
        self.log_baseline_reason(chain, &decision);
        if let Some(material) = scope {
            self.publish_scope_unit(chain, snapshot, material, decision, None).await?;
            return Ok(false);
        }
        self.logger.event("info","baseline_committed",json!({"chain_key":chain.key,"online_generation":snapshot.reference.online_generation,"journal_seq":snapshot.reference.journal_seq,"source":snapshot.source}));
        Ok(false)
    }
    async fn revoke_scope(&self, chain: &Chain) -> Result<()> {
        self.cancel_bank_wait(&chain.key);
        let old = {
            let mut store = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let old = store.current();
            store.suspend();
            old
        };
        let Some(old) = old else { return Ok(()) };
        if let Some(pg) = self.control.get() {
            let mut writer = self.writers[&chain.key].lock().await;
            let active = writer.as_mut().ok_or_else(|| err("LEASE_NOT_OWNED"))?;
            let unit = active.revocation(&old)?;
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .prepare(&unit)?;
            let cursor = active.publish_revocation(pg, &self.config, unit, &old).await?;
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .apply_prepared(cursor)?;
        } else {
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .revoke_local(old)?;
        }
        self.logger
            .event("warn", "scope_revoked", json!({"chain_key":chain.key}));
        Ok(())
    }
    async fn tick_chain(&self, chain: &Chain) {
        if *self.stream_stop.borrow() {
            return;
        }
        self.renew_chain(chain).await;
        let pending = self.pending_start(&chain.key);
        if self.source.is_some() && self.control.get().is_none() && !pending {
            return;
        }
        if self.source.is_none() && self.config.config.yellowstone.contains_key(&chain.key) {
            if pending {
                let result = self.initialize_chain(chain, false).await;
                if *self.stream_stop.borrow() {
                    return;
                }
                match result {
                    Ok(()) => {
                        if let Err(error) = self.clear_pending_start(&chain.key) {
                            self.logger.event(
                                "error",
                                "chain_start_retry_failed",
                                json!({"chain_key":chain.key,"error_code":error.0}),
                            );
                        }
                    }
                    Err(error) => {
                        if let Err(failure) = self.isolate_start_failure(chain, &error).await {
                            self.logger.event(
                                "error",
                                "chain_start_retry_failed",
                                json!({"chain_key":chain.key,"error_code":failure.0}),
                            );
                        }
                    }
                }
                return;
            }
            let stale = self.current(&chain.key).is_err();
            if stale {
                if let Err(error) = self.revoke_scope(chain).await {
                    self.logger.event(
                        "error",
                        "stream_scope_revocation_failed",
                        json!({"chain_key":chain.key,"error_code":error.0}),
                    );
                }
            }
            return;
        }
        let result = self.reanchor_locked(chain, pending).await;
        if *self.stream_stop.borrow() {
            return;
        }
        if let Err(e) = result {
            if e.0 == "LEASE_NOT_OWNED" {
                return;
            }
            if let Err(error) = self.revoke_scope(chain).await {
                self.logger.event(
                    "error",
                    "scope_revocation_failed",
                    json!({"chain_key":chain.key,"error_code":error.0}),
                );
            }
            if let Some(store) = self.stores.get(&chain.key) {
                if let Ok(mut s) = store.lock() {
                    s.suspend();
                }
            }
            if let Some(pg) = self.control.get() {
                let mut writer = self.writers[&chain.key].lock().await;
                if let Some(w) = writer.as_mut() {
                    w.close(pg, &self.config).await;
                }
                *writer = None;
            }
            self.logger.event(
                "error",
                "chain_sync_failed",
                json!({"chain_key":chain.key,"error_code":e.0}),
            );
        } else if pending {
            if let Err(error) = self.clear_pending_start(&chain.key) {
                self.logger.event(
                    "error",
                    "chain_start_retry_failed",
                    json!({"chain_key":chain.key,"error_code":error.0}),
                );
            }
        }
    }
    pub fn handler(&self) -> Router {
        Router::new()
            .route("/health/live", get(|| async { Json(json!({"live":true})) }))
            .route("/health/startup", get(startup))
            .route("/health/ready", get(ready))
            .route("/internal/config", get(config))
            .route("/internal/chains/{chain}/bootstrap", get(bootstrap))
            .route("/internal/checkpoints", post(checkpoint::publish))
            .route("/internal/checkpoints/status", get(checkpoint::status))
            .route(
                "/internal/chains/{chain}/checkpoint-catalog",
                get(checkpoint::catalog),
            )
            .route(
                "/internal/chains/{chain}/checkpoint-recovery-catalog",
                get(checkpoint::recovery_catalog),
            )
            .route(
                "/internal/chains/{chain}/checkpoint-retention-plan",
                get(checkpoint::retention_plan),
            )
            .route("/internal/chains/{chain}/stream-status", get(stream_status))
            .route(
                "/internal/chains/{chain}/history-status",
                get(history_status).post(history_pause),
            )
            .route(
                "/internal/chains/{chain}/history-gaps",
                get(history_gap_ledger).post(restore_waiting_history_gap_page),
            )
            .route(
                "/internal/chains/{chain}/history-archive/{dataset}/{revision}/{from}/{to}",
                get(history_archive_receipt),
            )
            .route(
                "/internal/chains/{chain}/history-archive/{dataset}/{revision}/{from}/{to}/restore-evidence",
                get(history_restore_evidence),
            )
            .route(
                "/internal/chains/{chain}/history-restore",
                post(history_restore),
            )
            .route(
                "/internal/chains/{chain}/history-native-bank/{segment}/{checksum}/{slot}/{blockhash}",
                get(history_native_bank),
            )
            .route(
                "/internal/chains/{chain}/history-native-bank-pair/{segment}/{checksum}/{first_slot}/{first_hash}/{second_slot}/{second_hash}",
                get(history_native_bank_pair),
            )
            .route(
                "/internal/chains/{chain}/history-native-bank-pair/{first_segment}/{first_checksum}/{first_slot}/{first_hash}/{second_segment}/{second_checksum}/{second_slot}/{second_hash}",
                get(history_native_bank_pair_across_segments),
            )
            .route(
                "/internal/chains/{chain}/discovery-evidence/{pool}/{phase}",
                get(discovery_evidence),
            )
            .route("/internal/chains/{chain}/source-refs", get(source_refs))
            .route(
                "/internal/chains/{chain}/source-reclamation-refs",
                get(source_reclamation_refs),
            )
            .route("/internal/chains/{chain}/baseline", get(baseline))
            .route("/internal/chains/{chain}/quote-head", get(quote_head))
            .route(
                "/internal/chains/{chain}/execution-bank",
                get(execution_bank),
            )
            .route("/internal/chains/{chain}/status", get(status))
            .route(
                "/internal/chains/{chain}/ensure-pool-scope",
                post(ensure_pool_scope),
            )
            .route("/internal/chains/{chain}/journal", get(journal))
            .route("/internal/chains/{chain}/scope-handoff", get(scope_handoff))
            .route("/internal/chains/{chain}/native-bank-pair", get(native_bank_pair))
            .route(
                "/internal/chains/{chain}/source-evidence",
                get(source_evidence),
            )
            .route("/metrics", get(metrics))
            .with_state(self.clone())
    }
    pub async fn close(&self) {
        self.started.store(false, Ordering::Release);
        self.stream_stop.send_replace(true);
        let parser = self.clone();
        // A dropped caller must not interrupt a prepared shutdown revocation.
        tokio::spawn(async move { parser.close_owned().await })
            .await
            .expect("parser shutdown task");
    }
    async fn close_owned(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        self.drain_chain_workers().await;
        let checkpoint_task = self.checkpoint_task.lock().await.take();
        if let Some(task) = checkpoint_task {
            let _ = task.await;
        }
        let _checkpoint_drain = self.checkpoint_gate.lock().await;
        self.history.close().await;
        // Stream exit can need a chain actor to settle its journal. Never hold
        // the registry or a chain guard while waiting for the stream to exit.
        let tasks = std::mem::take(&mut *self.stream_tasks.lock().await);
        for task in tasks {
            let _ = task.await;
        }
        for chain in &self.config.config.chains {
            let _drain = self.chain_actors[&chain.key].lock().await;
            if let Some(wal) = self.source_wals.get(&chain.key) {
                wal.drain().await;
            }
            if let Some(pg) = self.control.get() {
                if let Err(error) = self.revoke_scope(chain).await {
                    self.logger.event(
                        "error",
                        "scope_revocation_failed",
                        json!({"chain_key":chain.key,"error_code":error.0}),
                    );
                }
                let mut writer = self.writers[&chain.key].lock().await;
                if let Some(w) = writer.as_mut() {
                    w.close(pg, &self.config).await;
                }
                *writer = None;
            }
            self.stores[&chain.key]
                .lock()
                .map(|mut store| store.suspend())
                .ok();
        }
        self.started.store(false, Ordering::Release);
    }
    fn authorize(&self, headers: &HeaderMap) -> Result<()> {
        if !self.config.token.is_empty()
            && headers.get("authorization").and_then(|v| v.to_str().ok())
                != Some(&format!("Bearer {}", self.config.token))
        {
            return Err(err("UNAUTHORIZED"));
        }
        Ok(())
    }
    fn current(&self, chain: &str) -> Result<Snapshot> {
        self.current_for_read(chain, None)
    }

    fn current_for_read(
        &self,
        chain: &str,
        publishing: Option<&mut Option<StreamStatus>>,
    ) -> Result<Snapshot> {
        if *self.stream_stop.borrow() {
            return Err(err("CHAIN_NOT_READY"));
        }
        let stream = if self.source.is_none() && self.config.config.yellowstone.contains_key(chain) {
            let status = self.stream_status(chain)?;
            if status.phase != "LIVE" {
                if let Some(marker) = publishing.filter(|_| status.publishing_bank()) {
                    *marker = Some(status);
                }
                return Err(err("CHAIN_NOT_READY"));
            }
            let original = self
                .config
                .config
                .chains
                .iter()
                .find(|c| c.key == chain)
                .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
            Some((original, status))
        } else {
            None
        };
        let snapshot = self.stores
            .get(chain)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .current()
            .ok_or_else(|| err("CHAIN_NOT_READY"))?;
        if let Some((original, status)) = stream {
            self.check_serving_receipt(original, &snapshot, &status)?;
            if now_ms().saturating_sub(snapshot.reference.block.timestamp_ms)
                > self.config.config.baseline_age_ms(chain)
            {
                return Err(err("BASELINE_TOO_OLD"));
            }
        }
        Ok(snapshot)
    }
}
fn check_finalized_rpc_position(block: &BlockRef, previous: &BlockRef) -> Result<()> {
    if block.number_or_slot < previous.number_or_slot {
        return Err(err("FINALIZED_BASELINE_REGRESSION"));
    }
    if block.number_or_slot == previous.number_or_slot && block != previous {
        return Err(err("FINALIZED_BASELINE_CONFLICT"));
    }
    Ok(())
}

fn check_stream_history_gap_budget(snapshot: &Snapshot, limit: usize) -> Result<()> {
    if snapshot.history_gaps.len() > limit {
        return Err(err("STREAM_HISTORY_GAP_LIMIT"));
    }
    Ok(())
}

fn finalized_history_prefix(gaps: &[Gap], anchor_slot: u64) -> Vec<Gap> {
    gaps.iter()
        .filter(|gap| {
            (gap.reason.starts_with("HEAD_FIRST_") || gap.reason == "FINALIZED_RPC_HISTORY_GAP")
                && gap.from <= gap.to
                && gap.to < anchor_slot
        })
        .cloned()
        .collect()
}

fn finalized_rpc_floor(
    local: Option<BlockRef>,
    journal: Option<&SnapshotRef>,
) -> Result<Option<BlockRef>> {
    let Some(journal) = journal.map(|reference| &reference.block) else {
        return Ok(local);
    };
    if let Some(local) = &local {
        if local.number_or_slot >= journal.number_or_slot {
            check_finalized_rpc_position(local, journal)?;
            return Ok(Some(local.clone()));
        }
    }
    Ok(Some(journal.clone()))
}

fn failure(e: xone_domain::Error) -> (StatusCode, Json<Value>) {
    let status = match e.0.as_str() {
        "UNAUTHORIZED" => StatusCode::UNAUTHORIZED,
        "UNKNOWN_CHAIN" | "SOLANA_DISCOVERY_EVIDENCE_NOT_FOUND" => StatusCode::NOT_FOUND,
        "HISTORY_GAP_LEDGER_PIN_MISMATCH"
        | "HISTORY_GAP_LEDGER_PREFIX_PENDING"
        | "HISTORY_GAP_LEDGER_IMPORT_NOT_WAITING"
        | "HISTORY_GAP_LEDGER_IMPORT_CONFLICT" => StatusCode::CONFLICT,
        "INVALID_CURSOR"
        | "SOLANA_DISCOVERY_EVIDENCE_REQUEST"
        | "HISTORY_GAP_LEDGER_QUERY"
        | "HISTORY_GAP_LEDGER_PIN_INVALID"
        | "HISTORY_GAP_ARCHIVE_PAGE_INVALID"
        | "HISTORY_GAP_LEDGER_IMPORT_PAGE_INVALID"
        | "HISTORY_GAP_LEDGER_PAGE_LIMIT" => StatusCode::BAD_REQUEST,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    };
    (status, Json(json!({"error":e.0})))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryGapLedgerQuery {
    limit: Option<usize>,
    after: Option<u64>,
    through: Option<u64>,
    sha256: Option<String>,
}

async fn history_gap_ledger(
    State(parser): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
    Query(query): Query<HistoryGapLedgerQuery>,
) -> std::result::Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    use crate::store::{read_page, LedgerPin};

    if parser.config.token.is_empty() {
        return Err(failure(err("UNAUTHORIZED")));
    }
    parser.authorize(&headers).map_err(failure)?;
    let limit = query.limit.unwrap_or(16);
    let after = query.after.unwrap_or(0);
    let pin = match (query.through, query.sha256) {
        (None, None) if after == 0 => None,
        (Some(ordinal), Some(sha256)) => Some(LedgerPin { ordinal, sha256 }),
        _ => return Err(failure(err("HISTORY_GAP_LEDGER_QUERY"))),
    };
    let store = parser
        .stores
        .get(&chain)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?
        .clone();
    let permit = parser
        .history_gap_reads
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("HISTORY_GAP_LEDGER_BUSY")))?;
    let work = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let store = store.lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
        read_page(&store, &chain, limit, after, pin.as_ref())
    });
    let timeout = Duration::from_millis(parser.config.config.journal.request_timeout_ms);
    let page = tokio::time::timeout(timeout, work)
        .await
        .map_err(|_| failure(err("HISTORY_GAP_LEDGER_DEADLINE")))?
        .map_err(|_| failure(err("HISTORY_GAP_LEDGER_WORKER")))?
        .map_err(failure)?;
    Ok(Json(page))
}

async fn restore_waiting_history_gap_page(
    State(parser): State<Parser>,
    Path(chain): Path<String>,
    request: axum::extract::Request,
) -> std::result::Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    use crate::store::LedgerPage;

    if parser.config.token.is_empty() {
        return Err(failure(err("UNAUTHORIZED")));
    }
    parser.authorize(request.headers()).map_err(failure)?;
    if !parser.started.load(Ordering::Acquire) || *parser.stream_stop.borrow() {
        return Err(failure(err("PARSER_NOT_STARTED")));
    }
    let store = parser
        .stores
        .get(&chain)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?
        .clone();
    let topic = parser
        .config
        .config
        .journal
        .kafka
        .topics
        .get(&chain)
        .ok_or_else(|| failure(err("KAFKA_TOPIC_CONFIG")))?
        .clone();
    let permit = parser
        .history_gap_reads
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("HISTORY_GAP_LEDGER_BUSY")))?;
    let timeout = Duration::from_millis(parser.config.config.journal.request_timeout_ms);
    let max_body = MAX_HISTORY_GAP_ARCHIVE_BYTES.min(parser.config.config.api.max_body_bytes);
    let progress = tokio::time::timeout(timeout, async {
        let raw = axum::body::to_bytes(request.into_body(), max_body)
            .await
            .map_err(|_| err("HISTORY_GAP_ARCHIVE_PAGE_INVALID"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let page: LedgerPage = serde_json::from_slice(&raw)
                .map_err(|_| err("HISTORY_GAP_ARCHIVE_PAGE_INVALID"))?;
            let pin = page
                .pin
                .as_ref()
                .ok_or_else(|| err("HISTORY_GAP_ARCHIVE_PAGE_INVALID"))?;
            let last = page
                .records
                .last()
                .ok_or_else(|| err("HISTORY_GAP_ARCHIVE_PAGE_INVALID"))?
                .ordinal;
            verify_archive_page(&page, pin, last, &topic)?;
            let mut store = store.lock().map_err(|_| err("STATE_LOCK_POISONED"))?;
            store.import_waiting_history_gap_page(&chain, pin, &page.records)
        })
        .await
        .map_err(|_| err("HISTORY_GAP_LEDGER_WORKER"))?
    })
    .await
    .map_err(|_| failure(err("HISTORY_GAP_LEDGER_DEADLINE")))?
    .map_err(failure)?;
    Ok(Json(progress))
}

async fn discovery_evidence(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path((chain, pool, phase)): Path<(String, String, String)>,
) -> std::result::Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    if s.config.token.is_empty() {
        return Err(failure(err("UNAUTHORIZED")));
    }
    s.authorize(&headers).map_err(failure)?;
    let permit = s.archived_bank_reads.get(&chain).ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?
        .clone().try_lock_owned().map_err(|_| failure(err("WAL_ARCHIVED_BANK_READ_BUSY")))?;
    let work = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        s.read_discovery_evidence(&chain, &pool, &phase)
    });
    tokio::time::timeout(Duration::from_secs(30), work).await
        .map_err(|_| failure(err("WAL_ARCHIVED_BANK_DEADLINE")))?
        .map_err(|_| failure(err("WAL_SEGMENT_WORKER")))?
        .map(|body| ([(CONTENT_TYPE, "application/json")], body)).map_err(failure)
}

async fn startup(State(s): State<Parser>) -> impl IntoResponse {
    let started = s.started.load(Ordering::Acquire);
    (
        if started {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(json!({"started":started})),
    )
}
async fn ready(State(s): State<Parser>) -> impl IntoResponse {
    // Each probe only reads authority and committed state. A busy writer on
    // one chain must not hold up HTTP readiness for another qualified chain.
    let mut probes = tokio::task::JoinSet::new();
    for chain in &s.config.config.chains {
        let parser = s.clone();
        let key = chain.key.clone();
        probes.spawn(async move {
            parser.checked_current(&key).await.is_ok_and(|snapshot| {
                now_ms().saturating_sub(snapshot.reference.block.timestamp_ms)
                    <= parser.config.config.baseline_age_ms(&key)
            })
        });
    }
    let ready = tokio::time::timeout(
        Duration::from_millis(s.config.config.journal.request_timeout_ms),
        async {
            while let Some(result) = probes.join_next().await {
                if matches!(result, Ok(true)) {
                    return true;
                }
            }
            false
        },
    )
    .await
    .unwrap_or(false);
    (
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(json!({"ready":ready,"scope":"PARSER_STATE_SCOPE"})),
    )
}
async fn config(
    State(s): State<Parser>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    Ok(Json(
        json!({"release":s.config.release,"public_hash":s.config.public_hash,"economic_hash":s.config.economic_hash}),
    ))
}
async fn bootstrap(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<([(&'static str, &'static str); 1], Vec<u8>), (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    let bytes = s
        .checked_bootstrap(&chain, xone_kafka_transport::encode_bootstrap)
        .await
        .map_err(failure)?;
    Ok(([("content-type", "application/x-protobuf")], bytes))
}

impl Parser {
    async fn checked_bootstrap<T>(
        &self,
        chain: &str,
        convert: impl FnOnce(&xone_kafka_transport::Bootstrap) -> Result<T>,
    ) -> Result<T> {
        let before = self.checked_current(chain).await?;
        let encoded = {
            let store = self
                .stores
                .get(chain)
                .ok_or_else(|| err("UNKNOWN_CHAIN"))?
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let boot = store.bootstrap()?;
            if boot.snapshot.reference != before.reference {
                return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
            }
            convert(&boot)?
        };
        let after = self.checked_current(chain).await?;
        if before.reference != after.reference {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        Ok(encoded)
    }
}
async fn baseline(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<Snapshot>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    match s.current_after_bank(&chain, &headers).await {
        Ok(snapshot) => Ok(Json(snapshot)),
        Err(error)
            if matches!(
                error.0.as_str(),
                "CHAIN_NOT_READY"
                    | "STREAM_OWNER_EVIDENCE_CHANGED"
                    | "SCOPE_COMMIT_ATTEMPT_CHANGED"
                    | "SCOPE_READY_REFERENCE_CHANGED"
                    | "SCOPE_AUTHORITY_CHANGED"
            ) =>
        {
            if let Ok(publication) = s.retained_publication(&chain).await {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "error": "CHAIN_NOT_READY",
                        "publication": {
                            "kind": "BANK",
                            "publishedRef": publication.reference,
                        }
                    })),
                ));
            }
            if s.stream_status(&chain)
                .is_ok_and(|status| status.phase == "LIVE")
            {
                if let Ok(snapshot) = s.checked_current(&chain).await {
                    return Ok(Json(snapshot));
                }
            }
            Err(failure(error))
        }
        Err(error) => Err(failure(error)),
    }
}

async fn quote_head(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    let arrived = tokio::time::Instant::now();
    s.authorize(&headers).map_err(failure)?;
    let config = &s.config.config;
    let chain = config
        .chains
        .iter()
        .find(|c| c.key == key)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?;
    if s.source.is_some() || config.service.mode != "rpc" {
        return Err(failure(err("QUOTE_HEAD_UNAVAILABLE")));
    }
    let budget = bank_wait::head_budget_ms(&headers);
    let deadline = budget.map_or_else(
        || tokio::time::Instant::now() + Duration::from_millis(config.journal.request_timeout_ms),
        |budget| {
            arrived
                + Duration::from_millis(budget)
                    .min(Duration::from_millis(config.journal.request_timeout_ms))
        },
    );
    let mut stage = "first_check";
    tokio::time::timeout_at(deadline, async {
        let (reference, head) = s.observed_quote_head(chain, &headers, deadline, &mut stage).await?;
        Ok(Json(json!({
            "snapshotRef": reference,
            "observedHead": head,
            "observedAtMs": now_ms(),
        })))
    })
    .await
    .unwrap_or_else(|_| {
        stage = "deadline";
        Err(err("QUOTE_HEAD_UNAVAILABLE"))
    })
    .map_err(|error| {
        let error = if budget.is_some() && tokio::time::Instant::now() >= deadline {
            stage = "deadline";
            err("QUOTE_HEAD_UNAVAILABLE")
        } else {
            error
        };
        // Never include raw provider errors, request headers or untrusted
        // route parameters in the failure event.
        let code = match error.0.as_str() {
            "CHAIN_NOT_READY" | "QUOTE_HEAD_UNAVAILABLE" | "BASELINE_TOO_OLD"
            | "CONTROL_DEADLINE" | "CONTROL_SCOPE_FENCE_MISMATCH" | "LEASE_NOT_OWNED"
            | "SCOPE_READY_REFERENCE_CHANGED" | "STREAM_OWNER_EVIDENCE_CHANGED"
            | "STATE_LOCK_POISONED" | "STREAM_STATUS_LOCK" => error.0.as_str(),
            _ => "OWNER_READ_FAILED",
        };
        s.logger.event("warn", "quote_head_failed", json!({
            "chain_key":chain.key, "stage":stage, "error_code":code,
        }));
        failure(error)
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecutionBankQuery {
    slot: u64,
    blockhash: String,
    keys: String,
}

async fn execution_bank(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
    Query(query): Query<ExecutionBankQuery>,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    if query.keys.len() > 4499 {
        return Err(failure(err("BANK_SCOPE_INVALID")));
    }
    let keys: BTreeSet<_> = query.keys.split(',').collect();
    if keys.len() > 100
        || keys.iter().any(|key| {
            key.len() > 44
                || !bs58::decode(key)
                    .into_vec()
                    .is_ok_and(|bytes| bytes.len() == 32)
        })
    {
        return Err(failure(err("BANK_SCOPE_INVALID")));
    }
    let snapshot = s.checked_current(&chain).await.map_err(failure)?;
    if snapshot.reference.block.number_or_slot != query.slot
        || snapshot.reference.block.hash != query.blockhash
    {
        return Err(failure(err("BANK_REFERENCE_CHANGED")));
    }
    let proof = s.stores[&chain]
        .lock()
        .map_err(|_| failure(err("STATE_LOCK_POISONED")))?
        .execution_bank_accounts(&snapshot, &keys)
        .map_err(failure)?;
    if s.checked_current(&chain).await.map_err(failure)?.reference != snapshot.reference {
        return Err(failure(err("BANK_REFERENCE_CHANGED")));
    }
    Ok(Json(proof))
}

fn rpc_failure_report(
    configured: Option<&Chain>,
    chain: &Chain,
    failed_pool: Option<usize>,
    code: &str,
) -> Value {
    // Domain errors use fixed uppercase identifiers. Do not export free-form
    // transport/storage messages, response bodies or temporary scope values.
    let safe = code.contains('_')
        && code.len() <= 96
        && code
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_');
    let mut report = json!({"error_code": if safe { code } else { "BASELINE_FAILED" }});
    if let (Some(owner), Some(pool)) = (configured, failed_pool.and_then(|i| chain.pools.get(i))) {
        if let Some(known) = owner
            .pools
            .iter()
            .find(|p| p.id == pool.id && p.protocol == pool.protocol)
        {
            if matches!((serde_json::to_vec(known), serde_json::to_vec(pool)), (Ok(a), Ok(b)) if a == b)
            {
                report["pool_id"] = json!(known.id);
                report["protocol"] = json!(known.protocol);
            }
        }
    }
    report
}

async fn status(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    let current = s.checked_current(&chain).await;
    let diagnostic = s
        .baseline_failures
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&chain)
        .cloned();
    let snapshot = current.map_err(|error| {
        let (code, Json(mut body)) = failure(error);
        if let Some(report) = s.scope_timing.status(&chain, None) {
            body["recovery"] = report;
        }
        if let Some(report) = &diagnostic {
            body["baseline_last_failure"] = report.clone();
        }
        (code, Json(body))
    })?;
    let mut status = json!({"ready":true,"snapshot_ref":snapshot.reference,"history_gaps":snapshot.history_gaps,"readiness_scope":"PARSER_STATE_SCOPE"});
    status["recovery"] = s.scope_timing.status(&chain, Some(&snapshot)).unwrap_or(Value::Null);
    if let Some(report) = diagnostic {
        status["baseline_last_failure"] = report;
    }
    if let Some(selection) = s.baseline_selections.get(&chain) {
        status["baseline_rpc_selection"] = selection.status().map_err(failure)?;
    }
    if let Some(archive) = snapshot.history_gap_archive {
        status["history_gap_archive"] = json!(archive);
    }
    Ok(Json(status))
}
async fn journal(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    let after = q
        .get("after")
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| failure(err("INVALID_CURSOR")))?;
    let store = s
        .stores
        .get(&chain)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?
        .lock()
        .map_err(|_| failure(err("STATE_LOCK_POISONED")))?;
    Ok(Json(json!(store.journal(after, 100).map_err(failure)?)))
}
async fn scope_handoff(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> std::result::Result<Json<Option<crate::store::NativeCommitPair>>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    let after = q
        .get("after")
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| failure(err("INVALID_CURSOR")))?;
    let store = s
        .stores
        .get(&chain)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?
        .lock()
        .map_err(|_| failure(err("STATE_LOCK_POISONED")))?;
    Ok(Json(store.scope_handoff(after).map_err(failure)?))
}
async fn native_bank_pair(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(q): Query<BTreeMap<String, String>>,
) -> std::result::Result<Json<Option<crate::store::NativeCommitPair>>, (StatusCode, Json<Value>)> {
    if s.config.token.is_empty() {
        return Err(failure(err("UNAUTHORIZED")));
    }
    s.authorize(&headers).map_err(failure)?;
    let ending = q
        .get("ending")
        .map(|sequence| {
            sequence
                .parse::<u64>()
                .ok()
                .filter(|value| *value >= 2)
                .ok_or_else(|| failure(err("INVALID_CURSOR")))
        })
        .transpose()?;
    let chain = s
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == key)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?;
    if *s.stream_stop.borrow() || !s.config.config.yellowstone.contains_key(&key) {
        return Ok(Json(None));
    }
    let lease = if s.config.config.journal.transport == "kafka" {
        let writer = s.writers[&key].lock().await;
        let Some(writer) = writer.as_ref() else {
            return Ok(Json(None));
        };
        Some(writer.lease.clone())
    } else {
        None
    };
    let pair = s.stores[&key]
        .lock()
        .map_err(|_| failure(err("STATE_LOCK_POISONED")))?
        .native_bank_pair(lease.as_ref().map(|lease| lease.writer_epoch), ending)
        .map_err(failure)?;
    if pair.is_some() && lease.is_some() {
        match s.check_owner_authority(chain, lease.as_ref()).await {
            Ok(()) => (),
            Err(error) if error.0 == "LEASE_EXPIRED_OR_FENCED" => return Ok(Json(None)),
            Err(error) => return Err(failure(error)),
        }
    }
    if *s.stream_stop.borrow() {
        return Ok(Json(None));
    }
    Ok(Json(pair))
}
async fn stream_status(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<StreamStatus>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    Ok(Json(s.stream_status(&chain).map_err(failure)?))
}
async fn source_refs(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    // The ingress-ref lock spans the owner DB read. A staged ref is added before
    // prepare and removed only after commit/reconciliation, so this union is coherent.
    let ingress = s
        .ingest_refs
        .get(&chain)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?
        .lock()
        .map_err(|_| failure(err("SOURCE_REFS_LOCK")))?;
    let db = s
        .stores
        .get(&chain)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?
        .lock()
        .map_err(|_| failure(err("STATE_LOCK_POISONED")))?;
    let mut refs = db.protected_manifest_hashes().map_err(failure)?;
    refs.extend(ingress.iter().cloned());
    let shared = s.config.config.yellowstone.get(&chain).is_some_and(|stream| stream.shared_reclamation);
    Ok(Json(
        json!({"chain_key":chain,"protected_blockhashes":refs,"committed_slot":db.native_committed_slot().map_err(failure)?,"gc_permitted":!shared,"ready":false}),
    ))
}
async fn source_reclamation_refs(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> std::result::Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    if s.config.token.is_empty() {
        return Err(failure(err("UNAUTHORIZED")));
    }
    s.authorize(&headers).map_err(failure)?;
    let config = &s.config.config;
    let chain = config
        .chains
        .iter()
        .find(|chain| chain.key == key)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?;
    let stream = config
        .yellowstone
        .get(&key)
        .ok_or_else(|| failure(err("SOURCE_RECLAMATION_NOT_CONFIGURED")))?;
    if config.api.tls.is_none() || config.journal.transport != "kafka" || s.source.is_some() {
        return Err(failure(err("SOURCE_RECLAMATION_NOT_CONFIGURED")));
    }
    let source_ids = std::iter::once(stream.source_id.as_str())
        .chain(
            stream
                .failover_sources
                .iter()
                .map(|source| source.source_id.as_str()),
        )
        .collect::<BTreeSet<_>>();
    if !stream.shared_reclamation || source_ids.len() != 2 {
        return Err(failure(err("SOURCE_RECLAMATION_NOT_CONFIGURED")));
    }
    let pg = s
        .control
        .get()
        .filter(|_| s.started.load(Ordering::Acquire) && !*s.stream_stop.borrow())
        .ok_or_else(|| failure(err("SOURCE_RECLAMATION_NOT_READY")))?;
    // Serialize the read with local commits and promotion. No owner DB guard is
    // held during PostgreSQL I/O, and a busy actor does not block the requester.
    let _actor = s.chain_actors[&key]
        .try_lock()
        .map_err(|_| failure(err("SOURCE_RECLAMATION_NOT_READY")))?;
    let lease = s.writers[&key]
        .try_lock()
        .map_err(|_| failure(err("SOURCE_RECLAMATION_NOT_READY")))?
        .as_ref()
        .map(|writer| writer.lease.clone());
    let (mut refs, watermark) = {
        let ingress = s.ingest_refs[&key]
            .lock()
            .map_err(|_| failure(err("SOURCE_REFS_LOCK")))?;
        let store = s.stores[&key]
            .lock()
            .map_err(|_| failure(err("STATE_LOCK_POISONED")))?;
        let (mut refs, watermark) = store
            .native_reclamation_state(
                &key,
                lease.as_ref().map(|l| l.writer_epoch),
                &chain.genesis_hash,
            )
            .map_err(failure)?;
        refs.extend(ingress.iter().cloned());
        (refs, watermark)
    };
    if let (Some(lease), Some(watermark)) = (&lease, &watermark) {
        if lease.chain != key
            || lease.holder != config.control.instance_id
            || lease.owner_service != chain.owner_service
            || lease.assignment != chain.assignment_version
            || !source_ids.contains(watermark.source_id.as_str())
        {
            return Err(failure(err("SOURCE_RECLAMATION_OWNER_BINDING")));
        }
        // This check covers the exact holder, writer epoch, registry assignment,
        // generation, canonical epoch, unexpired lease and committed sequence.
        tokio::time::timeout(
            Duration::from_millis(config.control.renewal_ms),
            pg.check_committed_reference(lease, &watermark.reference),
        )
        .await
        .map_err(|_| failure(err("CONTROL_DEADLINE")))?
        .map_err(failure)?;
    }
    refs.extend(
        s.ingest_refs[&key]
            .lock()
            .map_err(|_| failure(err("SOURCE_REFS_LOCK")))?
            .iter()
            .cloned(),
    );
    if *s.stream_stop.borrow() {
        return Err(failure(err("SOURCE_RECLAMATION_NOT_READY")));
    }
    Ok((
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "version": 1,
            "chain_key": key,
            "genesis_hash": chain.genesis_hash,
            "owner_service": chain.owner_service,
            "owner_assignment_version": chain.assignment_version,
            "instance_id_sha256": crate::raydium::digest(config.control.instance_id.as_bytes()),
            "replica_id": config.journal.kafka.replica_id,
            "native_source_ids": source_ids,
            "protected_blockhashes": refs,
            "writer_watermark": watermark,
        })),
    ))
}
async fn source_evidence(
    State(s): State<Parser>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    s.authorize(&headers).map_err(failure)?;
    if !s.stores.contains_key(&chain) {
        return Err(failure(err("UNKNOWN_CHAIN")));
    }
    let recorder = s
        .source_wals
        .get(&chain)
        .ok_or_else(|| failure(err("SOURCE_EVIDENCE_DEBUG_SOURCE")))?;
    Ok(Json(recorder.status().map_err(failure)?))
}

fn append_storage_metrics(parser: &Parser, output: &mut String) {
    use std::fmt::Write;

    for (chain, store) in parser.stores.iter() {
        // A scrape must not queue another wait behind a commit or a reopen.
        match store.try_lock() {
            Ok(store) => store.append_storage_metrics(output, chain),
            Err(_) => {
                let _ = writeln!(
                    output,
                    "xone_rocksdb_metrics_available{{chain={chain:?}}} 0"
                );
            }
        }
    }
}

async fn metrics(State(s): State<Parser>) -> String {
    let mut output = format!(
        "xone_log_dropped_total {}\nxone_log_write_errors_total {}\nxone_checkpoint_cycles_total {}\nxone_checkpoint_failures_total {}\n",
        s.logger.counters.dropped.load(Ordering::Relaxed),
        s.logger.counters.write_errors.load(Ordering::Relaxed),
        s.checkpoint_metrics.cycles.load(Ordering::Relaxed),
        s.checkpoint_metrics.errors.load(Ordering::Relaxed)
    );
    s.checkpoint_metrics.append_ages(&mut output, now_ms());
    if let Ok(backlog) = tokio::task::spawn_blocking(move || {
        let mut backlog = String::new();
        append_storage_metrics(&s, &mut backlog);
        s.append_scope_metrics(&mut backlog);
        s.history.append_backlog_metrics(&mut backlog);
        backlog
    })
    .await
    {
        output.push_str(&backlog);
    }
    output
}
pub async fn run(config: ConfigSnapshot) -> Result<()> {
    serve(Parser::new(config)?).await
}
pub async fn serve(parser: Parser) -> Result<()> {
    let mut signal = Box::pin(shutdown());
    let startup = tokio::select! {
        biased;
        _ = &mut signal => {
            parser.close().await;
            return Ok(());
        },
        result = parser.start() => result,
    };
    if let Err(error) = startup {
        parser.close().await;
        return Err(error);
    }
    let listener = match tokio::net::TcpListener::bind(&parser.config.config.api.listen).await {
        Ok(listener) => listener,
        Err(_) => {
            parser.close().await;
            return Err(err("HTTP_LISTENER_FAILED"));
        }
    };
    serve_started_until(parser, listener, signal).await
}
pub(super) async fn serve_started_until(
    parser: Parser,
    listener: tokio::net::TcpListener,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let listeners = async {
        let api = &parser.config.config.api;
        let tls = api.tls.as_ref()
            .map(|files| files.server_config(&parser.config.root))
            .transpose()?;
        let grpc = match &api.state_control_listen {
            Some(address) => {
                let grpc_tls = tls.clone().ok_or_else(|| err("STATE_CONTROL_TLS_REQUIRED"))?;
                let tcp = tokio::net::TcpListener::bind(address).await
                    .map_err(|_| err("STATE_CONTROL_LISTENER_FAILED"))?;
                Some((tcp, grpc_tls))
            }
            None => None,
        };
        Ok::<_, xone_domain::Error>((tls, grpc))
    }.await;
    let (tls, grpc) = match listeners {
        Ok(listeners) => listeners,
        Err(error) => {
            parser.close().await;
            return Err(error);
        }
    };
    let background = parser.clone();
    let task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(
            background.config.config.journal.poll_interval_ms,
        ));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut stop = background.stream_stop.subscribe();
        while !*stop.borrow_and_update() {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = ticker.tick() => background.schedule_tick(),
            }
        }
    });
    let http = async {
        let shutdown = wait_for_server_shutdown(parser.stream_stop.subscribe());
        let result = match tls {
            Some(config) => {
                axum::serve(xone_http_tls::TlsListener::new(listener, config), parser.handler())
                    .with_graceful_shutdown(shutdown)
                    .await
            }
            None => axum::serve(listener, parser.handler())
                .with_graceful_shutdown(shutdown)
                .await,
        };
        result.map_err(|_| err("HTTP_SERVER_FAILED"))
    };
    let grpc = async {
        let shutdown = wait_for_server_shutdown(parser.stream_stop.subscribe());
        if let Some((tcp, config)) = grpc {
            state_control::serve(parser.clone(), tcp, config, shutdown).await
        } else {
            shutdown.await;
            Ok(())
        }
    };
    tokio::pin!(http, grpc, signal);
    let (http_result, grpc_result) = tokio::select! {
        _ = &mut signal => {
            parser.stream_stop.send_replace(true);
            tokio::join!(&mut http, &mut grpc)
        }
        result = &mut http => {
            parser.stream_stop.send_replace(true);
            (result, grpc.await)
        }
        result = &mut grpc => {
            parser.stream_stop.send_replace(true);
            (http.await, result)
        }
    };
    let _ = task.await;
    parser.close().await;
    parser.logger.flush();
    http_result.and(grpc_result)
}

async fn wait_for_server_shutdown(mut stop: tokio::sync::watch::Receiver<bool>) {
    let _ = stop.wait_for(|stop| *stop).await;
}

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {_ = tokio::signal::ctrl_c()=>{},_ = term.recv()=>{}}
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
#[path = "service_storage_metrics_tests.rs"]
mod storage_metrics_tests;

#[cfg(test)]
mod readiness_tests {
    use super::*;
    #[tokio::test]
    async fn chain_age_rejects_stale_rpc_and_yellowstone_anchors() {
        let mut cfg =
            xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
        let directory = std::env::temp_dir().join(format!(
            "xone-parser-age-{}-{}",
            std::process::id(),
            now_ms()
        ));
        cfg.config.state.path = directory.to_string_lossy().into_owned();
        cfg.config.chains[0].max_state_age_ms = Some(60_000);
        let parser = Parser::with_source(cfg, None).unwrap();
        let chain = &parser.config.config.chains[0];
        let mut snapshot = crate::owner_baseline::snapshot(now_ms());
        assert_eq!(snapshot.reference.block.chain_key, chain.key);
        parser.check_rpc_baseline(&snapshot, None, None).unwrap();
        normal_stream::require_fresh(&parser, chain, snapshot.reference.block.timestamp_ms)
            .unwrap();
        snapshot.reference.block.timestamp_ms -= 120_000;
        assert_eq!(
            parser
                .check_rpc_baseline(&snapshot, None, None)
                .unwrap_err()
                .0,
            "BASELINE_TOO_OLD"
        );
        assert_eq!(
            normal_stream::require_fresh(&parser, chain, snapshot.reference.block.timestamp_ms)
                .unwrap_err()
                .0,
            "BANK_MANIFEST_STALE"
        );
        drop(parser);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn parser_readiness_uses_parser_freshness_without_router_config() {
        let mut cfg =
            xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
        let directory = std::env::temp_dir().join(format!(
            "xone-parser-ready-{}-{}",
            std::process::id(),
            now_ms()
        ));
        cfg.config.state.path = directory.to_string_lossy().into_owned();
        cfg.config.routing.max_state_age_ms = 0;
        let snapshot = crate::owner_baseline::snapshot(now_ms());
        let source = Arc::new(move |_: &Chain| Ok(snapshot.clone()));
        let parser = Parser::with_source(cfg, Some(source)).unwrap();
        parser.start().await.unwrap();
        let response = ready(State(parser.clone())).await.into_response();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "parser readiness depends on omitted router configuration"
        );
        drop(parser);
        std::fs::remove_dir_all(directory).unwrap();
    }
}

fn spawn_owned_scope_recovery<F>(
    actor: tokio::sync::OwnedMutexGuard<()>,
    work: F,
) -> tokio::task::JoinHandle<Result<tokio::sync::OwnedMutexGuard<()>>>
where
    F: std::future::Future<Output = Result<()>> + Send + 'static,
{
    tokio::spawn(async move {
        // Keep exclusive ownership through the caller's post-commit checks.
        // A cancelled waiter still leaves the guard with the settling task.
        work.await?;
        Ok(actor)
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureScopeRequest {
    pool_ids: Vec<String>,
    expected_online_generation: u64,
}

// Only private StateControl accepts a pinned reference and a request budget.
// Keep the legacy HTTP schema generation-only.
struct ScopeAdmission {
    expected: SnapshotRef,
    deadline: tokio::time::Instant,
}

impl ScopeAdmission {
    fn permits_receipt(&self, result: &SnapshotRef) -> bool {
        let anchor = &self.expected;
        result == anchor
            || (result.block == anchor.block
                && result.writer_epoch == anchor.writer_epoch
                && result.canonical_epoch == anchor.canonical_epoch
                && result.owner_service == anchor.owner_service
                && result.owner_assignment_version == anchor.owner_assignment_version
                && result.schema_version == anchor.schema_version
                && result.online_generation > anchor.online_generation
                && result.journal_seq > anchor.journal_seq
                && result.scope_hash != anchor.scope_hash)
    }
}

fn check_scope_budget(deadline: Option<tokio::time::Instant>) -> Result<()> {
    if deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
        return Err(err("POOL_SCOPE_DEADLINE"));
    }
    Ok(())
}

struct EnsureScopeOutcome {
    reference: xone_domain::SnapshotRef,
    pool_ids: Vec<String>,
    strict_historical_bank_proof: bool,
}

async fn ensure_pool_scope(
    State(s): State<Parser>,
    Path(chain): Path<String>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> impl IntoResponse {
    let failure = |code, reason: &str| (code, Json(json!({"error":reason,"ready":false})));
    if s.authorize(&headers).is_err() {
        return failure(StatusCode::UNAUTHORIZED, "UNAUTHORIZED");
    }
    if !s.started.load(Ordering::Acquire) {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "PARSER_NOT_STARTED");
    }
    let body =
        match axum::body::to_bytes(request.into_body(), s.config.config.api.max_body_bytes).await {
            Ok(b) => b,
            Err(_) => return failure(StatusCode::BAD_REQUEST, "INVALID_POOL_SCOPE"),
        };
    let requested: EnsureScopeRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "INVALID_POOL_SCOPE"),
    };
    match ensure_scope(&s, chain, requested, None).await {
        Ok(outcome) => (
            StatusCode::OK,
            Json(json!({"ready":true,"scope":"PARSER_STATE_SCOPE","pool_ids":outcome.pool_ids,"snapshot_ref":outcome.reference,"history_blocks_readiness":false,"strict_historical_bank_proof":outcome.strict_historical_bank_proof})),
        ),
        Err((status, error)) => failure(status, &error.0),
    }
}

async fn ensure_scope(
    s: &Parser,
    chain: String,
    mut requested: EnsureScopeRequest,
    admission: Option<&ScopeAdmission>,
) -> std::result::Result<EnsureScopeOutcome, (StatusCode, xone_domain::Error)> {
    let failure = |code, reason: &str| Err((code, err(reason)));
    if !s.started.load(Ordering::Acquire) {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "PARSER_NOT_STARTED");
    }
    if requested.pool_ids.is_empty() || requested.pool_ids.len() > 1024 {
        return failure(StatusCode::BAD_REQUEST, "INVALID_POOL_SCOPE");
    }
    let Some(config) = s
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == chain)
        .cloned()
    else {
        return failure(StatusCode::NOT_FOUND, "UNKNOWN_CHAIN");
    };
    let config = match s.admitted_chain(&config) {
        Ok((chain, _, _)) => chain,
        Err(_) => {
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "ADMITTED_CATALOG_UNAVAILABLE",
            )
        }
    };
    let admitted_ids: std::collections::BTreeSet<_> =
        config.pools.iter().map(|pool| pool.id.as_str()).collect();
    let mut seen = std::collections::BTreeSet::new();
    for id in &requested.pool_ids {
        if id.is_empty() || !seen.insert(id.clone()) {
            return failure(StatusCode::BAD_REQUEST, "INVALID_POOL_SCOPE");
        }
        if !admitted_ids.contains(id.as_str()) {
            return failure(StatusCode::NOT_FOUND, "POOL_NOT_IN_ADMITTED_CATALOG");
        }
    }
    if s.source.is_none() && !s.config.config.yellowstone.contains_key(&chain) {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "SCOPE_VERSIONED_SOURCE_REQUIRED",
        );
    }
    let Ok(mut actor) = s.chain_actors[&chain].clone().try_lock_owned() else {
        return failure(StatusCode::TOO_MANY_REQUESTS, "CHAIN_ACTOR_BUSY");
    };
    if *s.stream_stop.borrow() {
        return failure(StatusCode::SERVICE_UNAVAILABLE, "PARSER_NOT_STARTED");
    }
    let previous = s
        .stores
        .get(&chain)
        .and_then(|store| store.lock().ok())
        .and_then(|store| store.previous());
    let generation = previous.as_ref().map_or(0, |r| r.online_generation);
    if requested.expected_online_generation == 0
        || requested.expected_online_generation != generation
    {
        return failure(StatusCode::CONFLICT, "POOL_SCOPE_GENERATION_CHANGED");
    }
    let deadline = admission.map(|a| a.deadline);
    if let Some(admission) = admission {
        // A new slot or writer may advance within one generation. Check the
        // full durable and serving references under the same actor as demand.
        let expected = &admission.expected;
        if previous.as_ref() != Some(expected)
            || expected.owner_service != config.owner_service
            || expected.owner_assignment_version != config.assignment_version
            || !s.current(&chain).is_ok_and(|v| v.reference == *expected)
        {
            return failure(StatusCode::CONFLICT, "POOL_SCOPE_REFERENCE_CHANGED");
        }
        check_scope_budget(deadline).map_err(|e| (StatusCode::GATEWAY_TIMEOUT, e))?;
    }
    if s.source.is_none() && s.config.config.yellowstone.contains_key(&chain) {
        let lease = s.writers[&chain]
            .lock()
            .await
            .as_ref()
            .map(|w| w.lease.clone());
        if let Err(error) = s.check_owner_authority(&config, lease.as_ref()).await {
            return failure(StatusCode::SERVICE_UNAVAILABLE, &error.0);
        }
        if *s.stream_stop.borrow() {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "PARSER_NOT_STARTED");
        }
        let current = s.current(&chain).ok();
        if admission.is_some_and(|a| current.as_ref().is_none_or(|v| v.reference != a.expected)) {
            return failure(StatusCode::CONFLICT, "POOL_SCOPE_REFERENCE_CHANGED");
        }
        let missing: Vec<_> = requested
            .pool_ids
            .iter()
            .filter(|id| {
                current
                    .as_ref()
                    .is_none_or(|snapshot| !snapshot.pools.iter().any(|pool| &pool.pool_id == *id))
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            let max_pools = s.config.config.yellowstone[&chain].max_catalog_pools;
            if let Err(error) = s.stores[&chain]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))
                .and_then(|mut db| {
                    check_scope_budget(deadline)?;
                    db.request_scope(&missing, generation, max_pools, &admitted_ids)
                })
            {
                return failure(StatusCode::SERVICE_UNAVAILABLE, &error.0);
            }
        }
        if current.is_some() && !missing.is_empty() {
            let prepared = s.prepare_cached_scope(&config, &missing, deadline);
            let (target, snapshot, material) = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    // Only a dependency gap before commit may fall back to a
                    // freshly requalified old view. A failed commit is ambiguous.
                    if error.0 == "SCOPE_DEPENDENCIES_INCOMPLETE" {
                        if let Some(a) = admission {
                            if s.retained_scope_ready(&chain, &a.expected).await {
                                return failure(
                                    StatusCode::FAILED_DEPENDENCY,
                                    "POOL_SCOPE_RETAINED",
                                );
                            }
                        }
                    }
                    return failure(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "POOL_SCOPE_STREAM_RECOVERY_PENDING",
                    );
                }
            };
            let recovery = s.clone();
            let task = spawn_owned_scope_recovery(actor, async move {
                check_scope_budget(deadline)?;
                recovery
                    .commit_snapshot(&target, snapshot, false, Some(material))
                    .await?;
                recovery.observe_published_scope(&target.key);
                Ok(())
            });
            actor = match task.await {
                Ok(Ok(guard)) => guard,
                _ => return failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "POOL_SCOPE_STREAM_RECOVERY_PENDING",
                ),
            };
        }
    }
    let fresh = |snapshot: &Snapshot| {
        let now = now_ms();
        snapshot.reference.block.timestamp_ms <= now.saturating_add(30_000)
            && now.saturating_sub(snapshot.reference.block.timestamp_ms)
                <= s.config.config.baseline_age_ms(&chain)
    };
    if !s.current(&chain).is_ok_and(|snapshot| fresh(&snapshot)) {
        if admission.is_some() {
            return failure(StatusCode::SERVICE_UNAVAILABLE, "POOL_SCOPE_NOT_READY");
        }
        if s.source.is_none() && s.config.config.yellowstone.contains_key(&chain) {
            return failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "POOL_SCOPE_STREAM_RECOVERY_PENDING",
            );
        }
        // Source reads already have their own budget. Once publication starts,
        // retain the actor until Kafka's bounded transaction settles, including
        // when the request waiter is dropped. Never timeout/drop a publish future.
        let recovery = s.clone();
        let recovery_chain = config.clone();
        let task = spawn_owned_scope_recovery(actor, async move {
            let result = recovery.reanchor_locked(&recovery_chain, false).await;
            if result.is_err() {
                if let Err(error) = recovery.revoke_scope(&recovery_chain).await {
                    recovery.logger.event(
                        "error",
                        "scope_revocation_failed",
                        json!({"chain_key":recovery_chain.key,"error_code":error.0}),
                    );
                }
                if let Some(store) = recovery.stores.get(&recovery_chain.key) {
                    if let Ok(mut store) = store.lock() {
                        store.suspend();
                    }
                }
                // Pending prepared data is reconciled through the normal owner
                // path before a later attempt; never forge a rollback result.
            }
            result
        });
        actor = match task.await {
            Ok(Ok(guard)) => guard,
            _ => return failure(StatusCode::SERVICE_UNAVAILABLE, "POOL_SCOPE_RESTORE_FAILED"),
        };
    }
    let snapshot = match s.checked_current(&chain).await {
        Ok(v) if fresh(&v) => v,
        _ => return failure(StatusCode::SERVICE_UNAVAILABLE, "POOL_SCOPE_NOT_READY"),
    };
    if admission.is_some_and(|a| !a.permits_receipt(&snapshot.reference)) {
        return failure(StatusCode::CONFLICT, "POOL_SCOPE_REFERENCE_CHANGED");
    }
    if requested
        .pool_ids
        .iter()
        .any(|id| !snapshot.pools.iter().any(|p| p.pool_id == *id))
    {
        return failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "POOL_SCOPE_DEPENDENCIES_INCOMPLETE",
        );
    }
    if !s
        .checked_current(&chain)
        .await
        .is_ok_and(|v| v.reference == snapshot.reference)
    {
        return failure(StatusCode::CONFLICT, "POOL_SCOPE_GENERATION_CHANGED");
    }
    let _actor = actor;
    requested.pool_ids.sort();
    Ok(EnsureScopeOutcome {
        reference: snapshot.reference,
        pool_ids: requested.pool_ids,
        strict_historical_bank_proof: s.source.is_none() && s.config.config.yellowstone.contains_key(&chain),
    })
}

#[cfg(test)]
#[path = "service_scope_tests.rs"]
mod scope_tests;

#[cfg(test)]
#[path = "service_block_commit_tests.rs"]
mod block_commit_tests;

#[cfg(test)]
#[path = "service_scope_race_tests.rs"]
mod scope_read_race_tests;

#[cfg(test)]
#[path = "service_quote_head_budget_tests.rs"]
mod quote_head_budget_tests;

async fn history_status(
    State(s): State<Parser>,
    Path(chain): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = s.authorize(&headers) {
        return failure(e);
    }
    match s.history.status(&chain) {
        Ok(status) => (StatusCode::OK, Json(json!(status))),
        Err(e) => failure(e),
    }
}
async fn history_archive_receipt(
    State(s): State<Parser>,
    Path((chain, dataset, revision, from, to)): Path<(String, String, u64, u64, u64)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = s.authorize(&headers) {
        return failure(e);
    }
    match s
        .history
        .archive_receipt(&chain, &dataset, revision, from, to)
    {
        Ok(receipt) => (StatusCode::OK, Json(json!(receipt))),
        Err(e) if e.0 == "HISTORY_ARCHIVE_NOT_FOUND" => {
            (StatusCode::NOT_FOUND, Json(json!({"error":e.0})))
        }
        Err(e) => failure(e),
    }
}
async fn history_restore_evidence(
    State(s): State<Parser>,
    Path((chain, dataset, revision, from, to)): Path<(String, String, u64, u64, u64)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = s.authorize(&headers) {
        return failure(e);
    }
    match s
        .history
        .restore_evidence(&chain, &dataset, revision, from, to)
    {
        Ok(evidence) => (StatusCode::OK, Json(json!(evidence))),
        Err(e)
            if matches!(
                e.0.as_str(),
                "HISTORY_ARCHIVE_NOT_FOUND" | "HISTORY_RESTORE_EVIDENCE_NOT_FOUND"
            ) =>
        {
            (StatusCode::NOT_FOUND, Json(json!({"error":e.0})))
        }
        Err(e) => failure(e),
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRestore {
    pages: Vec<crate::history_queue::HistoryArchivePin>,
}

async fn history_restore(
    State(s): State<Parser>,
    Path(chain): Path<String>,
    headers: HeaderMap,
    Json(body): Json<HistoryRestore>,
) -> impl IntoResponse {
    if s.config.token.is_empty() {
        return failure(err("UNAUTHORIZED"));
    }
    if let Err(e) = s.authorize(&headers) {
        return failure(e);
    }
    match s.history.restore_archive(&chain, body.pages).await {
        Ok(result) => (StatusCode::OK, Json(json!(result))),
        Err(e) => failure(e),
    }
}

async fn history_native_bank(
    State(s): State<Parser>,
    Path((chain, segment, checksum, slot, blockhash)): Path<(String, String, String, u64, String)>,
    headers: HeaderMap,
) -> axum::response::Response {
    history_native_banks(
        s, chain,
        vec![crate::segment_audit::RetainedBankPin { segment, checksum, slot, blockhash }],
        headers,
    ).await
}

async fn history_native_bank_pair(
    State(s): State<Parser>,
    Path((chain, segment, checksum, first_slot, first_hash, second_slot, second_hash)): Path<(
        String, String, String, u64, String, u64, String,
    )>,
    headers: HeaderMap,
) -> axum::response::Response {
    history_native_banks(
        s,
        chain,
        vec![
            crate::segment_audit::RetainedBankPin {
                segment: segment.clone(), checksum: checksum.clone(), slot: first_slot, blockhash: first_hash,
            },
            crate::segment_audit::RetainedBankPin {
                segment, checksum, slot: second_slot, blockhash: second_hash,
            },
        ],
        headers,
    )
    .await
}

async fn history_native_bank_pair_across_segments(
    State(s): State<Parser>,
    Path((chain, first_segment, first_checksum, first_slot, first_hash, second_segment, second_checksum, second_slot, second_hash)): Path<(
        String, String, String, u64, String, String, String, u64, String,
    )>,
    headers: HeaderMap,
) -> axum::response::Response {
    history_native_banks(
        s,
        chain,
        vec![
            crate::segment_audit::RetainedBankPin {
                segment: first_segment, checksum: first_checksum, slot: first_slot, blockhash: first_hash,
            },
            crate::segment_audit::RetainedBankPin {
                segment: second_segment, checksum: second_checksum, slot: second_slot, blockhash: second_hash,
            },
        ],
        headers,
    ).await
}

async fn history_native_banks(
    s: Parser,
    chain: String,
    pins: Vec<crate::segment_audit::RetainedBankPin>,
    headers: HeaderMap,
) -> axum::response::Response {
    if s.config.token.is_empty() {
        return failure(err("UNAUTHORIZED")).into_response();
    }
    if let Err(error) = s.authorize(&headers) {
        return failure(error).into_response();
    }
    let Some(gate) = s.archived_bank_reads.get(&chain) else {
        return (StatusCode::NOT_FOUND, Json(json!({"error":"WAL_ARCHIVED_SEGMENT_NOT_FOUND"}))).into_response();
    };
    let Ok(permit) = gate.clone().try_lock_owned() else {
        return failure(err("WAL_ARCHIVED_BANK_READ_BUSY")).into_response();
    };
    let config = s.config.clone();
    let stop = s.stream_stop.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (_request_lifetime, active) = tokio::sync::watch::channel(());
    let audit = tokio::task::spawn_blocking(move || {
        // A timed-out request keeps its permit until the reader exits.
        let _permit = permit;
        let cancelled = || {
            tokio::time::Instant::now() >= deadline || active.has_changed().is_err() || *stop.borrow()
        };
        crate::segment_audit::retained_bank_reports(&config, &chain, &pins, &cancelled)
    });
    match tokio::time::timeout_at(deadline, audit).await {
        Ok(Ok(Ok(body))) => ([(CONTENT_TYPE, "application/json")], body).into_response(),
        Ok(Ok(Err(error))) => {
            let status = match error.0.as_str() {
                "WAL_ARCHIVED_BANK_PIN" => StatusCode::BAD_REQUEST,
                "WAL_ARCHIVED_SEGMENT_NOT_FOUND" | "WAL_ARCHIVED_BANK_NOT_FOUND" => StatusCode::NOT_FOUND,
                "WAL_SEGMENT_EXPECTED_CHECKSUM" | "WAL_ARCHIVED_BANK_DISCONTINUITY" => StatusCode::CONFLICT,
                "WAL_ARCHIVED_BANK_REPORT_LIMIT" | "WAL_SCOPE_TRANSITION_PARENT_LIMIT" => StatusCode::PAYLOAD_TOO_LARGE,
                "WAL_ARCHIVED_BANK_DEADLINE" => StatusCode::GATEWAY_TIMEOUT,
                code if code.starts_with("WAL_SCOPE_TRANSITION_") || code.starts_with("STREAM_SCOPE_TRANSITION_") => StatusCode::CONFLICT,
                _ => return failure(error).into_response(),
            };
            (status, Json(json!({"error":error.0}))).into_response()
        }
        Ok(Err(_)) => failure(err("WAL_SEGMENT_WORKER")).into_response(),
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"error":"WAL_ARCHIVED_BANK_DEADLINE"})),
        ).into_response(),
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryPause {
    paused: bool,
}
async fn history_pause(
    State(s): State<Parser>,
    Path(chain): Path<String>,
    headers: HeaderMap,
    Json(body): Json<HistoryPause>,
) -> impl IntoResponse {
    if let Err(e) = s.authorize(&headers) {
        return failure(e).into_response();
    }
    match s.history.pause(&chain, body.paused).await {
        Ok(()) => history_status(State(s), Path(chain), headers)
            .await
            .into_response(),
        Err(e) => failure(e).into_response(),
    }
}
