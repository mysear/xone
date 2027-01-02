mod approval_sequence;
mod arbitrum_fee;
mod base_v3_execution;
mod cache_gc;
mod candidate_costs;
mod chain_capabilities;
pub mod checkpoint_replay;
mod cost_fallback;
mod curve_ng_execution;
mod direct_v2_preparation;
mod estimate;
mod evm_approval;
mod evm_preparation;
mod evm_receipt;
mod evm_request;
mod exact_out;
mod execution_binding;
mod execution_receipts;
pub use execution_receipts::LfjReplayJournal;
mod failure_fees;
pub mod historical_quote;
mod lfj_execution;
mod native_economics;
mod objective_bounds;
mod pool_state;
mod preparation;
pub mod price_publication;
mod remote_checkpoint;
mod router_build;
mod shared_candidates;
mod signed_op_comparison;
mod solana_simulation;
mod solana_valuation;
mod token_behavior;
mod transaction_economics;
mod transaction_lifecycle;
mod trident_execution;
mod unified_quote;
mod v4_execution;
mod wrapped_funding;
pub use exact_out::ExactOutRequest;
mod local_simulation;
mod peer_checkpoint;
mod quote_budget;
mod quote_cache;
mod quote_capacity;
mod quote_flight;
mod quote_metrics;
mod quote_refresh;
#[cfg(test)]
mod quote_queue_tests;
mod quote_trace;
mod quality_metrics;
mod quote_verification;
mod recovery_metrics;
mod state_control;
mod scope_recovery;
mod scope_paths;
mod state_policy;
mod tenant;
#[cfg(test)]
mod solana_owner_model_tests;
use quote_cache::QuoteCache;
use tenant::{Admission, Bucket};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use futures_util::{stream, StreamExt};
use num_traits::Zero;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
pub use state_policy::{Consistency, StatePolicy};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore};
use tower_http::cors::CorsLayer;
use xone_config::ConfigSnapshot;
use xone_domain::{err, hash, Amount, Pool, Record, Result, Snapshot};
use xone_execution_plan::{Context, Plan};
use xone_kafka_transport::{Bootstrap, Cursor, Reader, Unit};
use xone_observability::{now_ms, Logger};
use xone_state_replica::{QuotePolicy, QuoteView, QuoteViewBudget, Replica, SuspendedJournal};

const EXACT_IN_ENGINE: &str = "xone-router/0.1";

fn quote_policy(config: &ConfigSnapshot) -> Result<Arc<QuotePolicy>> {
    Ok(Arc::new(QuotePolicy {
        exact_in_engine: EXACT_IN_ENGINE,
        exact_out_engine: xone_execution_plan::exact_out::ENGINE,
        economic_policy_hash: config.economic_hash.clone(),
        search_policy_hash: state_policy::search_policy_hash(config)?,
    }))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Constraints {
    pub max_hops: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_sources: Option<Vec<String>>,
}

fn check_quote_sources(constraints: Option<&Constraints>) -> Result<()> {
    let allowed = constraints.and_then(|limits| limits.allow_sources.as_ref());
    if allowed.is_some_and(|sources| !sources.iter().any(|source| source == "local-amm")) {
        return Err(err("NO_ROUTE"));
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuoteRequest {
    pub chain_key: String,
    pub kind: String,
    pub sell_token: String,
    pub buy_token: String,
    pub sell_amount: Amount,
    #[serde(default)]
    pub caller: String,
    #[serde(default)]
    pub recipient: String,
    pub slippage_bps: u16,
    pub verification: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_policy: Option<StatePolicy>,
    pub constraints: Option<Constraints>,
}

impl QuoteRequest {
    pub fn validate(&self) -> Result<()> {
        if self.kind != "EXACT_IN" {
            return Err(err("QUOTE_KIND_UNSUPPORTED"));
        }
        if self.chain_key.starts_with("solana:") && self.sell_amount.0.bits() > 64 {
            return Err(err("EXACT_IN_SOLANA_AMOUNT_WIDTH"));
        }
        if self.sell_amount.0.is_zero()
            || self.sell_token == self.buy_token
            || self.sell_token.len() > 128
            || self.buy_token.len() > 128
            || self.slippage_bps > 10000
        {
            return Err(err("INVALID_REQUEST"));
        }
        if !["FAST", "VERIFIED"].contains(&self.verification.as_str()) {
            return Err(err("VERIFICATION_UNSUPPORTED"));
        }
        let funded = estimate::validate_addresses(
            &self.chain_key, &self.caller, &self.recipient, &self.verification,
        )?;
        for token in [&self.sell_token, &self.buy_token] {
            xone_execution_plan::exact_out::validate_chain_address(&self.chain_key, token)?;
        }
        if funded && self.chain_key.starts_with("evm:") {
            estimate::validate_exact_in_funder(&self.caller)?;
            estimate::validate_exact_in_funder(&self.recipient)?;
        }
        check_quote_sources(self.constraints.as_ref())
    }
}
// Reader::poll returns None both for an idle consumer and for a consumed
// BEGIN/CHUNK whose atomic unit is still incomplete. Preserve that distinction
// while draining a bounded number of frames; only complete units carry an
// applied checkpoint into Replica.
struct KafkaPollStep {
    unit: Option<Unit>,
    cursor: Cursor,
    progressed: bool,
}
fn drain_kafka_units(
    max_frames: usize,
    mut poll: impl FnMut() -> Result<KafkaPollStep>,
) -> Result<Vec<(Unit, Cursor)>> {
    let mut complete = Vec::new();
    for _ in 0..max_frames {
        let step = poll()?;
        if let Some(unit) = step.unit {
            complete.push((unit, step.cursor));
        } else if !step.progressed {
            break;
        }
    }
    Ok(complete)
}

fn check_live_quote_clock(timestamp_ms: u64, now: u64) -> Result<()> {
    if timestamp_ms > now.saturating_add(30_000) {
        return Err(err("STATE_CLOCK_SKEW"));
    }
    Ok(())
}

fn check_journal_quote_clock(kind: &str, timestamp_ms: u64) -> Result<()> {
    // Revocation barriers must take effect even when the existing view clock
    // was bad. Check only records capable of publishing quoteable state.
    if matches!(kind, "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT" | "REORG_COMMIT") {
        check_live_quote_clock(timestamp_ms, now_ms())?;
    }
    Ok(())
}

fn apply_kafka_unit(replica: &Replica, chain: &str, unit: Unit) -> Result<()> {
    if unit.snapshot.reference.block.chain_key != chain {
        return Err(err("JOURNAL_CHAIN_MISMATCH"));
    }
    check_journal_quote_clock(&unit.kind, unit.snapshot.reference.block.timestamp_ms)?;
    if unit.kind == "ONLINE_BASELINE_COMMIT" {
        return replica.install_baseline(unit.snapshot);
    }
    replica.apply_journal_snapshot(unit.kind, unit.snapshot, unit.normalized_facts)
}

fn align_kafka_checkpoint(
    cfg: &ConfigSnapshot,
    chain: &str,
    boot: Bootstrap,
    expected_topic_id: Option<&str>,
    from_applied: bool,
) -> Result<(Bootstrap, Reader)> {
    let kafka = &cfg.config.journal.kafka;
    let timeout = Duration::from_millis(cfg.config.journal.request_timeout_ms);
    let deadline = Instant::now() + timeout;
    let reader = if from_applied {
        let reader = open_kafka_reader(
            cfg,
            chain,
            &boot.cursor,
            &boot.snapshot.reference,
            expected_topic_id,
            timeout,
        )?;
        if expected_topic_id.is_none() {
            attest_kafka_snapshot(cfg, &boot, &reader, deadline)?;
        }
        reader
    } else {
        Reader::open_cold_checkpoint(
            &kafka.connection(&cfg.root)?,
            &format!("quote.{}.{}", chain, kafka.replica_id),
            &boot,
            cfg.config.journal.max_payload_bytes,
            kafka.max_tail_records,
            kafka_recovery_remaining(deadline)?,
            expected_topic_id,
        )?
    };
    align_kafka_reader(cfg, chain, boot, reader, deadline, kafka.max_tail_records)
}

fn open_kafka_reader(
    cfg: &ConfigSnapshot,
    chain: &str,
    cursor: &Cursor,
    reference: &xone_domain::SnapshotRef,
    expected_topic_id: Option<&str>,
    timeout: Duration,
) -> Result<Reader> {
    let journal = &cfg.config.journal;
    let kafka = &journal.kafka;
    let connection = kafka.connection(&cfg.root)?;
    let group = format!("quote.{}.{}", chain, kafka.replica_id);
    if let Some(id) = expected_topic_id {
        return Reader::open_with_expected_topic_id(
            &connection,
            &group,
            cursor,
            reference,
            journal.max_payload_bytes,
            kafka.max_tail_records,
            timeout,
            id,
        );
    }
    Reader::open_with_connection(
        &connection,
        &group,
        cursor,
        reference,
        journal.max_payload_bytes,
        kafka.max_tail_records,
        timeout,
    )
}

fn kafka_recovery_remaining(deadline: Instant) -> Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| err("KAFKA_STARTUP_REPLAY_DEADLINE"))
}

fn attest_kafka_snapshot(
    cfg: &ConfigSnapshot,
    boot: &Bootstrap,
    reader: &Reader,
    deadline: Instant,
) -> Result<()> {
    let journal = &cfg.config.journal;
    reader.attest_checkpoint(
        &journal.kafka.connection(&cfg.root)?,
        boot,
        journal.max_payload_bytes,
        journal.kafka.max_tail_records,
        kafka_recovery_remaining(deadline)?,
    )
}

fn align_kafka_reader(
    cfg: &ConfigSnapshot,
    chain: &str,
    boot: Bootstrap,
    mut reader: Reader,
    deadline: Instant,
    max_frames: usize,
) -> Result<(Bootstrap, Reader)> {
    if reader.reference() != Some(&boot.snapshot.reference) || reader.cursor() != boot.cursor {
        return Err(err("KAFKA_CHECKPOINT_CURSOR_MISMATCH"));
    }
    if reader.reached_startup_watermark()? {
        reader.verify_topic_id(kafka_recovery_remaining(deadline)?)?;
        return Ok((boot, reader));
    }

    let staged = Replica::with_quote_policy(
        cfg.config
            .chains
            .iter()
            .map(|c| (c.key.clone(), c.owner_service.clone(), c.assignment_version))
            .collect(),
        QuoteViewBudget::default(),
        quote_policy(cfg)?,
    );
    staged.restore_owner_checkpoint(boot.snapshot)?;
    let mut frames = 0;
    while !reader.reached_startup_watermark()? || !reader.at_committed_boundary() {
        let remaining = kafka_recovery_remaining(deadline)?;
        let before = reader.cursor();
        let unit = reader.poll(remaining.min(Duration::from_millis(50)))?;
        if reader.cursor() != before {
            frames += 1;
            if frames > max_frames {
                return Err(err("KAFKA_STARTUP_REPLAY_FRAME_LIMIT"));
            }
        }
        if let Some(unit) = unit {
            apply_kafka_unit(&staged, chain, unit)?;
        }
    }
    let view = staged.view(chain)?;
    let snapshot = Snapshot {
        reference: view.reference.clone(),
        pools: view.pools.to_vec(),
        source: view.source.clone(),
        history_gaps: view.history_gaps.clone(),
        history_gap_archive: view.history_gap_archive.clone(),
    };
    reader.verify_topic_id(kafka_recovery_remaining(deadline)?)?;
    Ok((
        Bootstrap {
            cursor: reader.cursor(),
            snapshot,
        },
        reader,
    ))
}

#[derive(Clone)]
struct Cached {
    view: Arc<QuoteView>,
    plan: Plan,
    response: Arc<Value>,
    expires: u64,
    request_hash: String,
    refresh: Option<Arc<quote_refresh::State>>,
    simulation_evidence: Option<Value>,
    shared_node_evidence: BTreeMap<String, Value>,
    shared_op_evidence: BTreeMap<String, Value>,
    shared_basis: BTreeMap<String, Arc<Plan>>,
    quote_verification_evidence: Option<Value>,
    evm_preparation: Option<evm_preparation::Prepared>,
}

impl QuoteCache<Cached> {
    fn lookup(&self, hash: &str, view: &QuoteView, cutoff: u64) -> Option<quote_cache::Lookup> {
        self.find(hash, |c| c.expires, |c| {
            c.view.source == view.source
                && c.expires > cutoff
                && c.view.is_valid()
                && state_policy::can_reuse_quote(&c.response)
        })
        .map(|(id, c)| {
            let hit = (
                id.clone(),
                c.plan.context.clone(),
                c.plan.plan_hash.clone(),
                c.view.clone(),
                c.expires,
                c.response.clone(),
                c.quote_verification_evidence.clone(),
            );
            (hit, c.refresh.as_ref().and_then(|s| s.hit(c.expires, cutoff)))
        })
    }
}

#[derive(Default)]
pub struct Metrics {
    trace_successes: AtomicU64,
    trace_skipped: AtomicU64,
    trace_attempted: AtomicU64,
    modes: quote_metrics::Modes,
    final_checks: quote_metrics::FinalChecks,
    quality: quality_metrics::Quality,
    pub(crate) recovery: recovery_metrics::RecoveryTimings,
    pub requests: AtomicU64,
    pub succeeded: AtomicU64,
    pub failed: AtomicU64,
    pub rate_limited: AtomicU64,
    pub estimate_started: AtomicU64,
    pub estimate_joined: AtomicU64,
    quote_chain_capacity_rejected: AtomicU64,
    quote_global_capacity_rejected: AtomicU64,
    quote_queue_waiting: AtomicU64,
    quote_queue_admitted: AtomicU64,
    quote_queue_joined: AtomicU64,
    quote_queue_timeout: AtomicU64,
    quote_queue_full: AtomicU64,
    quote_queue_cancelled: AtomicU64,
    refresh_started: AtomicU64,
    refresh_published: AtomicU64,
    refresh_failed: AtomicU64,
    refresh_skipped: AtomicU64,
    pub(crate) refresh_retries: AtomicU64,
    pub simulation_started: AtomicU64,
    pub simulation_success: AtomicU64,
    pub simulation_failed: AtomicU64,
    pub simulation_busy: AtomicU64,
}
type AppliedCursors = Arc<Mutex<BTreeMap<String, (xone_domain::SnapshotRef, Cursor)>>>;
// One channel per scheduled retry. Its owner is the background task alone:
// cancellation or failure drops the sender and releases every waiter.
struct BaselineRetry {
    published: tokio::sync::watch::Sender<std::sync::Weak<QuoteView>>,
    initial: Mutex<Vec<std::sync::Weak<Instant>>>,
    demand: tokio::sync::Notify,
    // Separate from the optional refresh on a live chain. A hint for a
    // suspended retry must not schedule another read after this attempt.
    hints: ChildHints,
}

impl BaselineRetry {
    // Neither the publication sender nor a suspended view may be kept alive
    // by a subscriber. A cancelled subscriber drops its own deadline.
    fn wait_initial(&self, until: Instant) -> Arc<Instant> {
        let deadline = Arc::new(until);
        let mut pending = self.initial.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|entry| entry.strong_count() != 0);
        pending.push(Arc::downgrade(&deadline));
        drop(pending);
        self.demand.notify_one();
        deadline
    }

    fn has_initial_waiter(&self) -> bool {
        self.initial.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .any(|entry| entry.upgrade().is_some_and(|until| *until > Instant::now()))
    }
}

// Waiters hold this hint, never the parent view. A queued wake without a
// surviving waiter cannot cause an owner read.
struct ChildRefresh {
    parent: xone_domain::SnapshotRef,
    until: Instant,
}

#[derive(Default)]
struct ChainSync {
    // Only the poller that saw a ready view lost to an owner baseline 503
    // can carry that identity to the next poll. Never pin a suspended bank.
    lock: AsyncMutex<std::sync::Weak<QuoteView>>,
    owner_replay: Mutex<Option<OwnerReplay>>,
    solana_owner_replay: Mutex<Option<SolanaOwnerReplay>>,
    live_hints: ChildHints,
    baseline_retry: Mutex<std::sync::Weak<BaselineRetry>>,
    applying_barrier: AtomicBool,
    observed_revocation_seq: AtomicU64,
    kafka_topic_id: Mutex<Option<String>>,
    archive_recovery: Mutex<Option<remote_checkpoint::ArchiveRecoveryReceipt>>,
    baseline: Mutex<Option<recovery_metrics::AppliedBaseline>>,
}

struct OwnerReplay {
    source: String,
    journal: SuspendedJournal,
    pinned: Snapshot,
    // Earlier checkpoints need only their canonical binding, not their banks.
    targets: BTreeMap<u64, (xone_domain::SnapshotRef, String)>,
}

struct SolanaOwnerReplay {
    source: String,
    origin: std::sync::Weak<QuoteView>,
    cursor: u64,
    proof_reference: xone_domain::SnapshotRef,
    targets: BTreeMap<u64, (xone_domain::SnapshotRef, String)>,
}

const OWNER_PAGE_SIZE: usize = 100;
const OWNER_PAGES_PER_POLL: usize = 2;

impl OwnerReplay {
    fn defer_baseline(&self) -> Result<bool> {
        // Beyond one poll's reach, stop adding bindings after four targets.
        // Inside that window there are at most 200 distinct remaining cursors
        // plus one newer tip, even if duplicate records slow down progress.
        Ok(self.targets.len() >= 4
            && self.pinned.reference.journal_seq.saturating_sub(self.journal.cursor()?)
                > (OWNER_PAGE_SIZE * OWNER_PAGES_PER_POLL) as u64)
    }
}

#[derive(Default)]
struct ChildHints {
    wake: tokio::sync::Notify,
    waiter: Mutex<std::sync::Weak<ChildRefresh>>,
}

impl ChildHints {
    fn hint_child(&self, parent: &xone_domain::SnapshotRef, until: Instant) -> Arc<ChildRefresh> {
        let mut slot = self.waiter.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = slot.upgrade() {
            if active.parent == *parent && active.until > Instant::now() {
                return active;
            }
        }
        let waiter = Arc::new(ChildRefresh { parent: parent.clone(), until });
        *slot = Arc::downgrade(&waiter);
        self.wake.notify_one();
        waiter
    }

    fn current(&self) -> Option<Arc<ChildRefresh>> {
        self.waiter.lock().unwrap_or_else(|e| e.into_inner()).upgrade()
    }
}

impl ChainSync {
    fn begin_baseline_retry(&self) -> Arc<BaselineRetry> {
        let (published, _) = tokio::sync::watch::channel(std::sync::Weak::new());
        let attempt = Arc::new(BaselineRetry {
            published, hints: ChildHints::default(), initial: Mutex::default(), demand: Default::default(),
        });
        *self.baseline_retry.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&attempt);
        attempt
    }

    fn active_retry(&self) -> Option<Arc<BaselineRetry>> {
        self.baseline_retry.lock().unwrap_or_else(|e| e.into_inner()).upgrade()
    }
}

struct JournalBatchFence<'a>(&'a AtomicBool);

impl Drop for JournalBatchFence<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}
#[derive(Clone)]
pub struct Api {
    constructed_at: Instant,
    readers: Arc<Mutex<BTreeMap<String, Reader>>>,
    chain_sync: Arc<BTreeMap<String, ChainSync>>,
    applied_cursors: AppliedCursors,
    pub config: Arc<ConfigSnapshot>,
    quote_policy: Arc<QuotePolicy>,
    search_policy: Arc<std::sync::OnceLock<state_policy::SearchPolicy>>,
    owner_tls_client: Option<reqwest::Client>,
    checkpoint_peer_tls_client: Option<reqwest::Client>,
    owner_state_control: BTreeMap<String, tonic::transport::Endpoint>,
    scope_recovery: Arc<scope_recovery::Catalog>,
    pub replica: Arc<Replica>,
    pub logger: Logger,
    cache: Arc<Mutex<QuoteCache<Cached>>>,
    exact_out_cache: Arc<Mutex<QuoteCache<exact_out::ExactOutCached>>>,
    permits: Arc<Semaphore>,
    chain_quote_permits: Arc<BTreeMap<String, Arc<Semaphore>>>,
    quote_queue: Option<Arc<quote_capacity::Queue>>,
    quote_refresh: Option<Arc<quote_refresh::Refresh>>,
    #[cfg(test)]
    refresh_before_publish: Option<quote_refresh::PublishHook>,
    local_simulation: Option<Arc<local_simulation::LocalSimulation>>,
    #[cfg(test)]
    refresh_fixture: Option<(xone_domain::SnapshotRef, Arc<local_simulation::LocalSimulation>)>,
    #[cfg(test)]
    owner_fixture: Option<Arc<dyn Fn(reqwest::Request) -> Result<Vec<u8>> + Send + Sync>>,
    evm_simulations: Arc<BTreeMap<String, Arc<local_simulation::LocalSimulation>>>,
    pancake_rpc: Option<local_simulation::PancakeRpc>,
    solana_sbf: Option<Arc<xone_simulation::solana_sbf::Engine>>,
    preparations: Arc<Mutex<BTreeMap<String, solana_simulation::Prepared>>>,
    evm_preparation_budget: Arc<Semaphore>,
    receipts: Option<Arc<Mutex<execution_receipts::Journal>>>,
    flights: Arc<BTreeMap<String, Arc<quote_flight::Flights>>>,
    estimate_flights: Arc<estimate::Flights>,
    quotas: Arc<tenant::Quotas>,
    pub metrics: Arc<Metrics>,
}

enum StateEndpoint<'a> {
    Owner(&'a str),
    OwnerBaseline(&'a str, Option<Instant>),
    OwnerHead(&'a str, Instant),
    Peer(&'a str),
}

#[derive(Debug)]
enum HttpSyncOutcome {
    Suspended(std::sync::Weak<QuoteView>),
    Retained(xone_domain::SnapshotRef),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BaselinePublication {
    kind: String,
    #[serde(rename = "publishedRef")]
    published_ref: xone_domain::SnapshotRef,
}

#[derive(Deserialize)]
struct BaselineUnavailable {
    error: String,
    #[serde(default)]
    publication: Option<BaselinePublication>,
}

fn parse_baseline_publication(body: &[u8]) -> Option<xone_domain::SnapshotRef> {
    if body.len() > 4096 {
        return None;
    }
    let reply = serde_json::from_slice::<BaselineUnavailable>(body).ok()?;
    (reply.error == "CHAIN_NOT_READY")
        .then_some(reply.publication?)
        .filter(|publication| publication.kind == "BANK")
        .map(|publication| publication.published_ref)
}

fn publication_matches_view(
    current: &xone_domain::SnapshotRef,
    published: &xone_domain::SnapshotRef,
) -> bool {
    if published == current {
        return true;
    }
    (published.online_generation == current.online_generation
        || current.online_generation.checked_add(1) == Some(published.online_generation))
        && state_policy::direct_child_snapshot(current, published)
}

// Only a suspended retry or a HEAD observation may briefly wait on a Bank.
// Baseline retries reserve at least half of both the HTTP and caller budgets
// for the response.
fn bank_wait_ms(remaining: Duration, request_timeout_ms: u64) -> u64 {
    let budget = remaining.min(Duration::from_millis(request_timeout_ms));
    (budget / 2).min(Duration::from_millis(100)).as_millis() as u64
}

// A strict HEAD request performs another real RPC after this wait. Keep two
// thirds of the smaller budget for that RPC so the total remains within the
// caller's deadline. Preserve a zero result so no header is sent when the
// original wait would have been zero.
fn owner_head_bank_wait_ms(remaining: Duration, request_timeout_ms: u64) -> u64 {
    let original = bank_wait_ms(remaining, request_timeout_ms);
    if original == 0 {
        return 0;
    }
    let budget = remaining.min(Duration::from_millis(request_timeout_ms));
    original.min((budget / 3).as_millis().max(1) as u64)
}

fn state_url_in_scope(path: &str, base: &str) -> bool {
    let (Ok(path), Ok(base)) = (reqwest::Url::parse(path), reqwest::Url::parse(base)) else {
        return false;
    };
    path.origin() == base.origin()
        && path
            .path()
            .strip_prefix(base.path().trim_end_matches('/'))
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
}

impl Api {
    pub fn new(config: ConfigSnapshot) -> Result<Self> {
        let limits = config
            .config
            .api
            .quote_view_budget
            .ok_or_else(|| err("QUOTE_VIEW_BUDGET_REQUIRED"))?;
        let budget = QuoteViewBudget {
            per_chain_views: limits.per_chain_views,
            total_views: limits.total_views,
            per_chain_bytes: limits.per_chain_bytes,
            total_bytes: limits.total_bytes,
        };
        Self::with_quote_view_budget(config, budget)
    }

    pub fn with_quote_view_budget(config: ConfigSnapshot, budget: QuoteViewBudget) -> Result<Self> {
        config.config.validate("dex-router")?;
        xone_config::QuoteViewBudgetConfig {
            per_chain_views: budget.per_chain_views,
            total_views: budget.total_views,
            per_chain_bytes: budget.per_chain_bytes,
            total_bytes: budget.total_bytes,
        }
        .validate()?;
        let owner_state_control = state_control::owner_endpoints(&config)?;
        let journal = &config.config.journal;
        let mtls_client = |tls: Option<&xone_config::TlsFiles>| {
            tls.map(|tls| {
                reqwest::Client::builder()
                    .no_proxy()
                    .https_only(true)
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(Duration::from_millis(journal.request_timeout_ms))
                    .use_preconfigured_tls(tls.client_config(&config.root)?)
                    .build()
                    .map_err(|_| err("STATE_CLIENT_CONFIG"))
            })
            .transpose()
        };
        let owner_tls_client = mtls_client(journal.source_tls.as_ref())?;
        let checkpoint_peer_tls_client = mtls_client(journal.checkpoint_peer_tls.as_ref())?;
        let local_simulation = local_simulation::LocalSimulation::load(&config)?;
        let solana_sbf = if config.config.api.solana_runtime_manifest.is_empty() {
            None
        } else {
            Some(Arc::new(xone_simulation::solana_sbf::Engine::load(
                &config.resolve(&config.config.api.solana_runtime_manifest),
            )?))
        };
        if config.config.simulation.solana_candidate_cost_max_plans > 0
            && !solana_sbf
                .as_ref()
                .is_some_and(|engine| engine.uses_rpc_capture())
        {
            return Err(err("SOLANA_CANDIDATE_CAPTURE_REQUIRED"));
        }
        let receipts = if config.config.api.transaction_receipt_journal.is_empty() {
            None
        } else {
            Some(Arc::new(Mutex::new(execution_receipts::Journal::open(
                &config.resolve(&config.config.api.transaction_receipt_journal),
                usize::from(config.config.api.transaction_max_pending.max(1)),
            )?)))
        };
        let owners = config
            .config
            .chains
            .iter()
            .map(|c| (c.key.clone(), c.owner_service.clone(), c.assignment_version))
            .collect();
        let concurrency = config.config.api.quote_concurrency;
        let chain_sync = config
            .config
            .chains
            .iter()
            .map(|chain| (chain.key.clone(), ChainSync::default()))
            .collect();
        let flights = config
            .config
            .chains
            .iter()
            .map(|chain| (chain.key.clone(), Arc::default()))
            .collect();
        let chain_quote_permits = if config.config.chains.len() > 1 && concurrency > 1 {
            config
                .config
                .chains
                .iter()
                .map(|chain| (chain.key.clone(), Arc::new(Semaphore::new(concurrency - 1))))
                .collect()
        } else {
            BTreeMap::new()
        };
        let logger = Logger::new(&config);
        let quote_policy = quote_policy(&config)?;
        let metrics = Metrics {
            modes: quote_metrics::Modes::new(config.config.chains.iter().map(|c| c.key.clone())),
            ..Metrics::default()
        };
        Ok(Self {
            quote_queue: quote_capacity::Queue::new(&config),
            quote_refresh: None,
            #[cfg(test)]
            refresh_before_publish: None,
            quotas: Arc::new(tenant::Quotas::new(&config)),
            scope_recovery: Arc::new(scope_recovery::catalog(&config)),
            constructed_at: Instant::now(),
            readers: Arc::new(Mutex::new(BTreeMap::new())),
            chain_sync: Arc::new(chain_sync),
            applied_cursors: Arc::new(Mutex::new(BTreeMap::new())),
            config: Arc::new(config),
            owner_tls_client,
            checkpoint_peer_tls_client,
            owner_state_control,
            replica: Arc::new(Replica::with_quote_policy(owners, budget, quote_policy.clone())),
            quote_policy,
            search_policy: Arc::default(),
            logger,
            cache: Arc::new(Mutex::new(QuoteCache::new(|c: &Cached| &c.request_hash))),
            exact_out_cache: Arc::new(Mutex::new(QuoteCache::new(|c: &exact_out::ExactOutCached| &c.request_hash))),
            permits: Arc::new(Semaphore::new(concurrency)),
            chain_quote_permits: Arc::new(chain_quote_permits),
            local_simulation: local_simulation.legacy,
            #[cfg(test)]
            refresh_fixture: None,
            #[cfg(test)]
            owner_fixture: None,
            evm_simulations: Arc::new(local_simulation.by_chain),
            pancake_rpc: local_simulation.pancake_rpc,
            solana_sbf,
            preparations: Arc::new(Mutex::new(BTreeMap::new())),
            evm_preparation_budget: Arc::new(Semaphore::new(32 * 1024 * 1024)),
            receipts,
            flights: Arc::new(flights),
            estimate_flights: Arc::default(),
            metrics: Arc::new(metrics),
        })
    }
    fn has_evm_simulation(&self) -> bool {
        self.local_simulation.is_some() || !self.evm_simulations.is_empty()
    }

    fn evm_simulation_for(&self, chain: &str) -> Option<&Arc<local_simulation::LocalSimulation>> {
        // The loopback refresh replay has a second immutable, independently
        // priced fixture. Only the replica can make that fixture current.
        #[cfg(test)]
        if let Some((reference, backend)) = &self.refresh_fixture {
            if self.replica.view(chain).is_ok_and(|view| view.reference == *reference) {
                return Some(backend);
            }
        }
        self.evm_simulations.get(chain).or_else(|| {
            self.local_simulation.as_ref()
                .filter(|backend| backend.fixture().state_anchor.chain_key == chain)
        })
    }
    fn baseline_is_fresh(&self, chain: &str, timestamp: u64, now: u64) -> bool {
        check_live_quote_clock(timestamp, now).is_ok()
            && now.saturating_sub(timestamp) <= self.config.config.baseline_age_ms(chain)
    }
    fn check_view(&self, v: &QuoteView) -> Result<()> {
        self.checked_current_view(v).map(drop)
    }
    fn checked_current_view(&self, v: &QuoteView) -> Result<(Arc<QuoteView>, u64)> {
        if !v.is_valid() {
            return Err(err("SNAPSHOT_REORGED"));
        }
        let chain = &v.reference.block.chain_key;
        let current = self.replica.view(chain)?;
        if self.quote_policy.economic_policy_hash != self.config.economic_hash
            || v.policy() != Some(self.quote_policy.as_ref())
            || current.policy() != Some(self.quote_policy.as_ref())
        {
            return Err(err("QUOTE_VIEW_POLICY_MISMATCH"));
        }
        if !v.is_valid()
            || current.reference.online_generation != v.reference.online_generation
            || current.reference.canonical_epoch != v.reference.canonical_epoch
            || current.reference.scope_hash != v.reference.scope_hash
            || (current.reference.writer_epoch != v.reference.writer_epoch
                && !current.continues_after_writer_change(v))
            || current.reference.owner_service != v.reference.owner_service
            || current.reference.owner_assignment_version != v.reference.owner_assignment_version
            || current.reference.adapter_set_hash != v.reference.adapter_set_hash
            || current.reference.schema_version != v.reference.schema_version
        {
            return Err(err("SNAPSHOT_REORGED"));
        }
        if self.chain_sync.get(chain).is_some_and(|state| {
            let floor = state.observed_revocation_seq.load(Ordering::Acquire);
            state.applying_barrier.load(Ordering::Acquire)
                || (floor != 0 && v.reference.journal_seq <= floor)
        }) {
            return Err(err("CHAIN_NOT_READY"));
        }
        let now = now_ms();
        let timestamp = v.reference.block.timestamp_ms;
        check_live_quote_clock(timestamp, now)?;
        let age = now.saturating_sub(timestamp);
        if age > self.config.config.state_age_ms(chain) {
            return Err(err("STATE_TOO_OLD"));
        }
        if !v.is_valid() {
            return Err(err("SNAPSHOT_REORGED"));
        }
        // A pinned quote can outlive multiple ordinary block commits. Only the
        // actual current publication may advance the local recovery milestones.
        if current.reference == v.reference {
            self.observe_qualified_view(v);
        }
        Ok((current, now))
    }
    fn cors_layer(&self) -> CorsLayer {
        let origins = if self.config.config.api.cors_allowed_origins.is_empty() {
            vec![
                "http://127.0.0.1:5173".to_string(),
                "http://localhost:5173".to_string(),
            ]
        } else {
            self.config.config.api.cors_allowed_origins.clone()
        };
        CorsLayer::new()
            .allow_origin(
                origins
                    .iter()
                    .filter_map(|o| o.parse::<axum::http::HeaderValue>().ok())
                    .collect::<Vec<_>>(),
            )
            .allow_methods([axum::http::Method::GET, axum::http::Method::POST])
            .allow_headers([
                axum::http::header::AUTHORIZATION,
                axum::http::header::CONTENT_TYPE,
            ])
            .expose_headers([axum::http::header::RETRY_AFTER, axum::http::HeaderName::from_static("x-request-id")])
            .max_age(Duration::from_secs(600))
    }
    pub fn handler(&self) -> Router {
        let routes = Router::new()
            .route("/v1/quote", post(quote))
            .route("/v1/quote-exact-out", post(exact_out::quote))
            .route("/v1/quotes", post(unified_quote::quote))
            .route_layer(axum::middleware::from_fn_with_state(
                quote_trace::Policy::new(self),
                quote_trace::http,
            ))
            .route("/health/live", get(|| async { Json(json!({"live":true})) }))
            .route("/health/startup", get(ready))
            .route("/health/ready", get(ready))
            .route("/metrics", get(metrics))
            .route("/v1/chains", get(chain_capabilities::chains))
            .route("/v1/pools/{id}", get(pool_state::get_pool))
            .route("/v1/quote-options", get(quote_options))
            .route("/v1/quotes/{id}/build", post(build_transaction))
            .route("/v1/quotes/{id}/prepare", post(preparation::prepare))
            .route(
                "/v1/chains/{chain}/pools/{pool}/prepare-orca-reward",
                post(preparation::prepare_orca_reward),
            )
            .route(
                "/v1/chains/{chain}/pools/{pool}/prepare-rayclmm-reward",
                post(preparation::prepare_rayclmm_reward),
            )
            .route(
                "/v1/quotes/{id}/prepare-evm",
                post(evm_preparation::prepare),
            )
            .route(
                direct_v2_preparation::ENDPOINT,
                post(direct_v2_preparation::prepare),
            )
            .route(
                "/v1/quotes/{id}/preparations/{preparation}/simulate-independent",
                post(solana_simulation::simulate),
            )
            .route(
                "/v1/quotes/{id}/preparations/{preparation}/verify-signature",
                post(transaction_lifecycle::verify_wallet),
            )
            .route(
                "/v1/quotes/{id}/preparations/{preparation}/submit",
                post(transaction_lifecycle::submit),
            )
            .route(
                "/v1/transactions/{signature}",
                get(transaction_lifecycle::receipt),
            )
            .route(
                "/v1/transactions/lfj/receipt",
                post(evm_receipt::lfj::receipt),
            )
            .route(
                "/v1/transactions/lfj/approval-receipt",
                post(evm_receipt::lfj::approval_receipt),
            )
            .route(
                "/v1/transactions/pancake-v3/receipt",
                post(evm_receipt::pancake::receipt),
            )
            .route(
                "/v1/transactions/pancake-v3/tracked",
                post(evm_receipt::pancake::tracked),
            )
            .route(
                "/v1/transactions/base-split/receipt",
                post(evm_receipt::base_split::receipt),
            )
            .route(
                "/v1/transactions/evm/tracked",
                post(evm_receipt::tracked::page),
            )
            .route(
                "/v1/transactions/solana/tracked",
                post(transaction_lifecycle::tracked::page),
            )
            .route(
                "/v1/quotes/{id}/preparations/{hash}/simulate-evm",
                post(evm_preparation::simulate),
            )
            .route(
                "/v1/quotes/{id}/preparations/{hash}/review-evm",
                post(evm_preparation::review),
            )
            .route(
                "/v1/quotes/{id}/preparations/{hash}/verify-evm",
                post(evm_preparation::verify),
            )
            .route("/v1/quotes/{id}/simulate", post(simulate_transaction))
            .route(
                "/v1/quotes/{id}/compare-signed-op",
                post(signed_op_comparison::compare),
            )
            .route("/internal/quotes/{id}/evidence", get(evidence))
            .route("/internal/chains/{chain}/status", get(chain_status))
            .route("/internal/config", get(config))
            .route(
                "/internal/native-valuation/reload",
                post(reload_native_valuation),
            )
            .route(
                "/internal/native-valuation/publication",
                post(native_publication),
            );
        let routes = if peer_checkpoint::serve_on_public_api(self) {
            routes.route(
                peer_checkpoint::PATH,
                get(peer_checkpoint::development_checkpoint),
            )
        } else {
            routes
        };
        routes
            .layer(DefaultBodyLimit::max(self.config.config.api.max_body_bytes))
            .layer(self.cors_layer())
            .with_state(self.clone())
    }
    pub async fn quote(&self, request: QuoteRequest) -> Result<Value> {
        self.quote_for(request, Admission::Admin).await.map_err(public_quote_error)
    }
    async fn quote_for(&self, request: QuoteRequest, admission: Admission<'_>) -> Result<Value> {
        admission.check_request(&request.chain_key, &request.kind, &request.verification, request.constraints.as_ref())?;
        request.validate()?;
        let (budget, _) = estimate::routing_limits(&self.config.config.routing, request.constraints.as_ref())?;
        let pair = Some((request.sell_token.as_str(), request.buy_token.as_str(), budget));
        let queue_key = || hash(&request).map(Some);
        if request.caller.is_empty() {
            return self
                .quote_with_current_view_keyed(&request.chain_key, admission, pair, queue_key, |view, deadline, scope| {
                    self.estimate(request.clone().into(), view, deadline, scope)
                })
                .await;
        }
        let verified_backend = self.verified_backend(
            &request.verification,
            &request.chain_key,
            &request.sell_token,
            &request.buy_token,
        )?;
        self.quote_with_current_view_keyed(&request.chain_key, admission, pair, queue_key, |view, deadline, scope| {
            self.quote_exact_in_at(&request, view, verified_backend.clone(), deadline, scope, None)
        })
        .await
    }

    async fn quote_exact_in_at(
        &self,
        request: &QuoteRequest,
        view: Arc<QuoteView>,
        verified_backend: Option<Arc<local_simulation::LocalSimulation>>,
        deadline: Instant,
        scope: scope_recovery::Quality,
        refresh: Option<Arc<quote_flight::Permit>>,
    ) -> Result<Value> {
        let admission = quote_metrics::Stage::Admission.start();
        let refreshing = refresh.is_some();
        self.check_quote_view(&view, refreshing)?;
        let solana_costs = candidate_costs::solana_enabled(&self.config, &request.chain_key);
        let verified_solana = solana_costs && request.verification == "VERIFIED";
        if verified_solana && !solana_simulation::has_versioned_bank(&view) {
            return Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"));
        }
        let evm_backend = self.evm_simulation_for(&request.chain_key);
        let sim = &self.config.config.simulation;
        let evm_costs = !solana_costs && sim.candidate_cost_max_plans > 0
            && sim.evm_native_valuation(&request.chain_key).is_some();
        let cost_backend = if evm_costs {
            evm_backend
                .map(|b| b.pin_prices())
                .transpose()?
        } else {
            None
        };
        let price_identity = cost_backend.as_ref().and_then(|b| b.price_identity());
        let search_strategy = xone_routing::EXACT_IN_SEARCH_STRATEGY;
        let search_policy_hash = self.search_policy_hash()?;
        let mut identity = json!({"request":request,"view_id":view.view_id,"policy":self.config.economic_hash,
            "engine":EXACT_IN_ENGINE,"candidate_search":search_strategy,
            "search_policy_hash":search_policy_hash});
        if let Some(price) = price_identity {
            identity["candidate_price_book"] = json!(price);
        }
        scope.bind(&mut identity);
        let request_hash = hash(&identity)?;
        quote_trace::bind(&view, &request_hash, false, false);
        drop(admission);
        let refreshable = (refreshing || self.quote_refresh.is_some()) && quote_refresh::eligible(
            &request.verification, request.state_policy.is_some(), cost_backend.is_some(),
            solana_costs, scope.retained(), scope.truncated,
        );
        if refreshing && !refreshable {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        let (existing, quote_permit) = if let Some(permit) = refresh {
            (None, Some(permit))
        } else {
            self.admit_with_refresh(
                (&request.chain_key, &request_hash),
                deadline,
                verified_backend.is_some(),
                &self.cache,
                |cache| {
                    let cutoff = quote_flight::reuse_cutoff(
                        now_ms(),
                        self.config.config.api.quote_timeout_ms,
                        self.config.config.routing.quote_ttl_ms,
                    );
                    cache.lookup(&request_hash, &view, cutoff)
                },
                || (quote_refresh::Request::ExactIn(request.clone()), view.clone()),
            ).await?
        };
        if let Some((id, context, plan_hash, cached_view, expires, response, evidence)) = existing {
            let _binding = quote_metrics::Stage::Binding.start();
            execution_binding::verify(&id, &cached_view, &context, &plan_hash, &response)?;
            if verified_backend.is_some() {
                self.recheck_verified_quote(evidence.as_ref(), &cached_view, expires, deadline)
                    .await?;
            }
            self.check_view(&cached_view)?;
            let mut response = Arc::unwrap_or_clone(response);
            publish_history_gap_quality(&view, &mut response["quality"]);
            response["quality"]["source"] = json!(view.source);
            self.apply_state_policy(
                &cached_view,
                request.state_policy.as_ref(),
                deadline,
                &mut response,
            )
            .await?;
            if expires <= now_ms() {
                return Err(err("QUOTE_EXPIRED"));
            }
            if let Some(backend) = &cost_backend {
                backend.check_current_prices()?;
            }
            if Instant::now() >= deadline {
                return Err(err("BUDGET_EXHAUSTED"));
            }
            return Ok(response);
        }
        let prepare = quote_metrics::Stage::Prepare.start();
        let verified_backend = self.prepare_verified_backend(
            verified_backend,
            cost_backend.as_ref(),
            &view,
            [&request.caller, &request.recipient],
            deadline,
        ).await?;
        let cost_backend = cost_backend.map(|backend| verified_backend.clone().unwrap_or(backend));
        let worker_permit = quote_permit.clone();
        let traversal_consumed = state_policy::quote_traversal_counter();
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let routing = self.config.config.routing.clone();
        let policy = self.config.economic_hash.clone();
        let worker_view = view.clone();
        let req = request.clone();
        let quote_config = self.config.clone();
        let worker_verifier = verified_backend.clone();
        let solana_verifier = self.solana_sbf.clone().filter(|_| verified_solana);
        let mut cost_model = (solana_costs || evm_costs).then(|| {
            candidate_costs::Model::new(
                self,
                cost_backend.clone(),
                view.clone(),
                cancelled.clone(),
                deadline,
                req.verification == "VERIFIED",
            )
        });
        drop(prepare);
        let task = quote_metrics::spawn_quote(move || {
            let traversal_limit = routing.max_touched_ticks;
            let calculate = || {
                let _permit = worker_permit;
                if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    return Err(err("BUDGET_EXHAUSTED"));
                }
                let (search_budget, allocation_limits) =
                    estimate::routing_limits(&routing, req.constraints.as_ref())?;
                let funds = xone_routing::Funds {
                    sender: &req.caller,
                    recipient: &req.recipient,
                };
                let verified_scope = worker_verifier.as_ref().map(|verifier| {
                    verifier.verified_route_scope(&quote_config, &worker_view.pools, false)
                });
                let solana_genesis = quote_config.config.chains.iter()
                    .find(|chain| chain.key == req.chain_key)
                    .map(|chain| chain.genesis_hash.as_str())
                    .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
                let admits_ordered = |allocation: &xone_optimizer::Allocation| {
                    verified_scope.as_ref().is_none_or(|scope| scope.admits_ordered(
                        allocation.routes.iter().map(|route| route.path.edges.as_slice()),
                    ))
                };
                // The same deadline participates in the plan hash for both stages.
                let mut pinned_context = None;
                let make_context = || -> Result<Context> {
                    let expires = now_ms()
                        .checked_add(routing.quote_ttl_ms)
                        .ok_or_else(|| err("TIMESTAMP_OVERFLOW"))?;
                    Ok(Context {
                        chain_key: req.chain_key.clone(),
                        caller: req.caller.clone(),
                        recipient: req.recipient.clone(),
                        sell_token: req.sell_token.clone(),
                        buy_token: req.buy_token.clone(),
                        slippage_bps: req.slippage_bps,
                        deadline_ms: expires,
                    })
                };
                let candidate_cutoff = crate::state_policy::candidate_refinement_cutoff(deadline);
                let mut pruning = candidate_costs::Pruning::for_model(cost_model.as_ref());
                let search_time = quote_metrics::Stage::Search.start();
                let candidates = xone_routing::search_with_candidate_costs(
                    &worker_view.graph,
                    &worker_view.pools,
                    (&req.sell_token, &req.buy_token),
                    &req.sell_amount,
                    search_budget,
                    xone_routing::SearchExecution {
                        max_pools_per_hop: routing.max_pools_per_hop,
                        control: Some(xone_routing::SearchControl {
                            cancel: &cancelled,
                            deadline,
                        }),
                        funds: Some(funds),
                    },
                    xone_routing::SplitRefinement {
                        cutoff: candidate_cutoff,
                        max_splits: allocation_limits.max_splits,
                    },
                    |pool| {
                        (!trident_execution::quote_pool_enabled(&quote_config.config.api, pool, &req))
                            .then_some("TRIDENT_EXECUTION_UNAVAILABLE")
                            .or_else(|| verified_scope.as_ref().and_then(|scope| scope.exclusion(pool)))
                            .or_else(|| solana_simulation::verified_pool_exclusion(
                                solana_verifier.as_deref(), solana_genesis, pool,
                            ))
                    },
                    &mut |paths| pruning.prices(
                        cost_model.as_mut(), paths, allocation_limits.max_splits, candidate_cutoff,
                        |path| {
                            let Some(allocation) = candidate_costs::Pruning::exact_in(path, &req.sell_amount) else {
                                return Ok(None);
                            };
                            if !admits_ordered(&allocation) {
                                return Ok(None);
                            }
                            let context = match &mut pinned_context {
                                Some(context) => context,
                                None => pinned_context.insert(make_context()?),
                            };
                            let Some(plan) = crate::admit_quote_plan(xone_execution_plan::build(
                                context, &allocation, &worker_view.reference, &policy,
                            ))? else {
                                return Ok(None);
                            };
                            Ok(Some(candidate_costs::ordered_exact_in(worker_view.clone(), plan)))
                        },
                    ),
                )?;
                drop(search_time);
                pruning.observe_search_limits(
                    candidates.fee_probe_path_limit_hit,
                    candidates.fee_probe_deadline_hit,
                );
                let context = match pinned_context {
                    Some(context) => context,
                    None => make_context()?,
                };
                let expires = context.deadline_ms;
                let refine_until = state_policy::allocation_refinement_cutoff(deadline);
                let mut gross_candidates = (worker_verifier.is_some() && cost_model.is_none())
                    .then(candidate_costs::GrossOrderedCandidates::new);
                let allocation_time = quote_metrics::Stage::Allocation.start();
                let (optimized, cost_ranking, ordered_alternatives) = if cost_model.is_some() || gross_candidates.is_some() {
                    let mut model = cost_model.take();
                    let plan_budget = model.as_mut().map(|model| {
                        let primary = xone_optimizer::primary_path_count(&candidates.candidates);
                        model.reserve_shared_attempts(
                            candidates.candidates[..primary].iter().map(|path| path.edges.as_slice()),
                            allocation_limits.max_splits,
                        );
                        model.set_allocation_cutoff(refine_until, primary, allocation_limits.max_evaluations);
                        model.ordinary_plan_budget()
                    });
                    let scored = xone_optimizer::optimize_with_budgeted_candidate_checks(
                        &worker_view.pools,
                        xone_optimizer::ExactInCandidates::from_search(&candidates),
                        &req.sell_amount,
                        allocation_limits,
                        xone_optimizer::RefinementExecution {
                            execution: xone_optimizer::OptimizationExecution {
                                budget: Some((&cancelled, deadline)),
                                funds: Some(funds),
                            },
                            refine_until,
                        },
                        xone_optimizer::cost_scoring::CandidateChecks {
                            priced_seed: candidates.priced_seed,
                            max_plans: plan_budget,
                            evaluate: &mut |allocation| {
                                use xone_optimizer::cost_scoring::CandidateCost;
                                if !admits_ordered(allocation) {
                                    return Ok(CandidateCost::SharedBasisOnly);
                                }
                                let Some(model) = model.as_mut() else {
                                    let admitted = admit_quote_plan(xone_execution_plan::validate_candidate(
                                        &context, allocation, &worker_view.reference,
                                    ))?.is_some();
                                    if let Some(gross) = gross_candidates.as_mut().filter(|_| admitted) {
                                        gross.consider(allocation, &allocation.sell_amount, &allocation.gross_buy_amount, false,
                                            |retained: &xone_optimizer::Allocation| {
                                                retained.routes.iter().map(|r| (&r.path.edges, &r.amount_in))
                                                    .eq(allocation.routes.iter().map(|r| (&r.path.edges, &r.amount_in)))
                                            },
                                        );
                                    }
                                    return Ok(if admitted { CandidateCost::Unavailable } else { CandidateCost::ExecutionRejected });
                                };
                                let Some(plan) = admit_quote_plan(xone_execution_plan::build(
                                    &context,
                                    allocation,
                                    &worker_view.reference,
                                    &policy,
                                ))? else {
                                    return Ok(CandidateCost::ExecutionRejected);
                                };
                                model.exact_in(plan)
                            },
                        },
                    )
                    .map_err(|error| {
                        allocation_search_error(
                            error,
                            candidates.budget_exhausted,
                            candidates.traversal_limit_hit,
                            candidates.insufficient_tick_data,
                        )
                    })?;
                    let (ranking, ordered) = if let Some(model) = model {
                        let selected = xone_execution_plan::build(&context, &scored.optimization.allocation, &worker_view.reference, &policy)?;
                        let (ranking, ordered) = model.finish(&scored.ranking, &selected.plan_hash);
                        (Some(ranking), ordered)
                    } else {
                        (None, candidate_costs::OrderedComparison::default())
                    };
                    (scored.optimization, ranking, ordered)
                } else {
                    let optimized = xone_optimizer::optimize_with_admission(
                        &worker_view.pools,
                        xone_optimizer::ExactInCandidates::from_search(&candidates),
                        &req.sell_amount,
                        allocation_limits,
                        xone_optimizer::RefinementExecution {
                            execution: xone_optimizer::OptimizationExecution {
                                budget: Some((&cancelled, deadline)),
                                funds: Some(funds),
                            },
                            refine_until,
                        },
                        &mut |allocation| {
                            if context.chain_key.starts_with("solana:") {
                                let Some(plan) = admit_quote_plan(xone_execution_plan::build(
                                    &context, allocation, &worker_view.reference, &policy,
                                ))? else {
                                    return Ok(false);
                                };
                                return preparation::admits_solana_swap_packet(
                                    &candidate_costs::ordered_exact_in(worker_view.clone(), plan),
                                );
                            }
                            admit_quote_plan(xone_execution_plan::validate_candidate(
                                &context, allocation, &worker_view.reference,
                            )).map(|admitted| admitted.is_some())
                        },
                    )
                    .map_err(|error| {
                        allocation_search_error(
                            error,
                            candidates.budget_exhausted,
                            candidates.traversal_limit_hit,
                            candidates.insufficient_tick_data,
                        )
                    })?;
                    (optimized, None, candidate_costs::OrderedComparison::default())
                };
                let plan = xone_execution_plan::build(
                    &context,
                    &optimized.allocation,
                    &worker_view.reference,
                    &policy,
                )?;
                let ordered_alternatives = if let Some(gross) = gross_candidates {
                    gross.finish(&plan.plan_hash, |allocation| {
                        let alternate = xone_execution_plan::build(&context, allocation, &worker_view.reference, &policy)?;
                        Ok(candidate_costs::ordered_exact_in(worker_view.clone(), alternate))
                    })?
                } else {
                    ordered_alternatives
                };
                let evidence_cutoff = state_policy::optional_evidence_cutoff(deadline);
                let route_settlements = exact_in_settlements(&plan.allocation, &plan.allocation.route_amounts)?;
                let can_refine_shared = || {
                    state_policy::optional_evidence_budget_available(&cancelled, evidence_cutoff)
                };
                let shared = shared_candidates::exact_in(
                    &worker_view.pools, &plan, &optimized.shared_split_candidates,
                    evidence_cutoff, &can_refine_shared,
                )?;
                let (evidence_paths, _) = objective_bounds::retained_candidate_paths(
                    candidates.candidates.iter().map(|path| path.edges.as_slice()),
                    candidates.candidates.deferred(),
                );
                drop(allocation_time);
                let objective_bounds = objective_bounds::evaluate(
                    &worker_view,
                    (&req.sell_token, &req.buy_token),
                    evidence_paths.iter().copied(),
                    candidates.candidates.len(),
                    xone_optimizer::constant_product_bound::Objective::ExactIn {
                        input: &req.sell_amount,
                        selected_output: &plan.allocation.gross_buy_amount,
                    },
                    objective_bounds::BoundSearch::new(
                        search_budget,
                        &cancelled,
                        evidence_cutoff,
                        candidates.budget_exhausted,
                    ).with_excluded_pools(&candidates.excluded_pools),
                    objective_bounds::AllocationBounds {
                        funds: Some(funds),
                        single_route_evaluations: optimized.single_route_evaluations,
                        independent_grid_evaluations: optimized.independent_grid_evaluations,
                        deadline_hit: optimized.refinement_deadline_hit,
                        allocation_limit_hit: optimized.allocation_limit_hit,
                        attained: optimized.attained_amount_bound,
                        off_grid_evaluations: optimized.off_grid_evaluations,
                        off_grid_pending: optimized.off_grid_pending,
                        selected_outside_grid: optimized.selected_outside_grid,
                    },
                    allocation_limits,
                )?;
                let candidate_search = json!({
                    "strategy": search_strategy,
                    "executionFeePruning": pruning.disclosure(false),
                    "supplement": candidates.supplement,
                    "retainedPaths": candidates.candidates.len(),
                    "candidatePoolIds": evidence_paths.iter()
                        .flat_map(|path| path.iter())
                        .map(|edge| edge.pool_id.as_str())
                        .collect::<std::collections::BTreeSet<_>>(),
                    "budgetExhausted": candidates.budget_exhausted,
                    "poolLimitHit": candidates.pool_limit_hit,
                    "candidateLimitDropped": candidates.candidate_limit_dropped,
                    "searchWorkLimitHit": candidates.search_work_limit_hit,
                    "traversalLimitHit": candidates.traversal_limit_hit,
                    "traversalBudget": candidate_traversal_budget(candidates.traversal),
                    "refinementDeadlineHit": candidates.refinement_deadline_hit,
                    "maxHops": search_budget.max_hops,
                    "maxCandidates": search_budget.max_candidates,
                    "maxExpansions": search_budget.max_expansions,
                    "maxPathEvaluations": search_budget.max_expansions,
                    "maxCandidateEvaluations": search_budget.max_expansions,
                    "maxPoolsPerHop": routing.max_pools_per_hop,
                    "probeParts": search_budget.split_parts,
                    "maxLabelsPerTokenPerHop": candidates.max_labels_per_token,
                    "droppedLabels": candidates.dropped_labels,
                    "expansions": candidates.expansions,
                    "prefixEvaluations": candidates.prefix_evaluations,
                    "candidateEvaluations": candidates.prefix_evaluations + candidates.evaluations,
                    "pathEvaluations": candidates.evaluations,
                });
                let single_route_baseline = optimized
                    .single_route_baseline
                    .as_ref()
                    .and_then(|baseline| {
                        objective_bounds::exact_in_baseline(
                            baseline,
                            &plan.allocation.gross_buy_amount,
                            optimized.single_route_evaluations,
                            candidates.candidates.len(),
                        )
                    });
                let optional_evidence_deadline_hit = shared.deadline_hit || Instant::now() >= evidence_cutoff;
                if cancelled.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    return Err(err("BUDGET_EXHAUSTED"));
                }
                Ok((
                    plan,
                    optimized.ordered_execution_available,
                    candidates.budget_exhausted || optimized.budget_exhausted,
                    candidates.expansions,
                    expires,
                    optimized.evaluations,
                    optimized.budget_exhausted,
                    optimized.grid_exhaustive,
                    optimized.used_independent_grid,
                    optimized.refinement_deadline_hit,
                    cost_ranking,
                    ordered_alternatives,
                    candidate_search,
                    candidates.excluded_pools,
                    objective_bounds,
                    single_route_baseline,
                    shared,
                    route_settlements,
                    optional_evidence_deadline_hit,
                ))
            };
            state_policy::calculate_quote_traversal(
                traversal_limit, traversal_consumed.as_deref(), deadline, calculate,
            )
        });
        let (
            (
                plan,
                ordered_execution_available,
                exhausted,
                expansions,
                expires,
                optimizer_evaluations,
                allocation_exhausted,
                grid_exhaustive,
                used_independent_grid,
                refinement_deadline_hit,
                cost_ranking,
                ordered_alternatives,
                candidate_search,
                excluded_pools,
                objective_bounds,
                single_route_baseline,
                shared,
                route_settlements,
                optional_evidence_deadline_hit,
            ),
            traversal_usage,
        ) = quote_metrics::finish_quote(task, deadline).await?;
        let response_time = quote_metrics::Stage::Response.start();
        self.check_view(&view)?;
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let mut identity =
            json!({"request_hash":request_hash,"expires":expires});
        let route_settlement_hash = route_settlements.as_ref()
            .map(|settlements| exact_in_settlement_hash(&plan.plan_hash, settlements))
            .transpose()?;
        let protocol_view_ids = view.protocol_bindings(
            plan.allocation
                .routes
                .iter()
                .flat_map(|r| r.path.edges.iter().map(|e| e.pool_id.as_str())),
        )?;
        let candidate_scope: Vec<_> = view.pools.iter()
            .filter(|pool| !excluded_pools.contains_key(&pool.pool_id))
            .map(|pool| &pool.pool_id)
            .collect();
        let mut response = json!({"kind":"EXACT_IN","protocolViewIds":protocol_view_ids,"requestHash":request_hash,"chainKey":request.chain_key,"snapshotRef":view.reference,"ownerService":view.reference.owner_service,"onlineGeneration":view.reference.online_generation,"scopeHash":view.reference.scope_hash,"quoteViewId":view.view_id,"graphVersion":view.graph_version,"engineVersion":EXACT_IN_ENGINE,"economicPolicyHash":self.config.economic_hash,"configRelease":self.config.release,"sellAmount":request.sell_amount,"consumedIn":plan.allocation.sell_amount,"refund":plan.allocation.refund,"grossBuyAmount":plan.allocation.gross_buy_amount,"minBuyAmount":plan.min_buy_amount,"netBuyAmountEstimate":Value::Null,"costs":cost_fallback::costs(&self.config.config.routing.route_activation_cost),"routes":plan.allocation.routes,"planHash":plan.plan_hash,"verification":{"level":"INDICATIVE","success":false,"reason":"INDEPENDENT_SIMULATION_UNAVAILABLE"},"validity":{"expiresAtMs":expires,"canonicalEpoch":view.reference.canonical_epoch},"quality":{"costRanking":cost_fallback::ranking(false),"budgetExhausted":exhausted,"candidateScope":candidate_scope,"excludedPools":excluded_pools,"source":view.source,"historyIndependent":true,"optimalityClaim":"HEURISTIC_WITHIN_SCOPE","allocationSearch":{"evaluations":optimizer_evaluations,"exhaustiveWithinGrid":grid_exhaustive,"budgetExhausted":allocation_exhausted},"expansions":expansions}});
        publish_history_gap_quality(&view, &mut response["quality"]);
        token_behavior::publish(&view, &mut response["quality"]);
        response["quality"]["candidateSearch"] = candidate_search;
        if let Some(settlements) = route_settlements {
            response["routeSettlements"] = settlements;
            response["routeSettlementHash"] = json!(route_settlement_hash);
        }
        response["quality"]["optionalEvidenceDeadlineHit"] = optional_evidence_deadline_hit.into();
        response["searchPolicyHash"] = json!(search_policy_hash);
        response["searchPolicyLimits"] = self.search_policy_limits();
        response["quality"]["quoteTimeoutMs"] = self.config.config.api.quote_timeout_ms.into();
        response["quality"]["allocationSearch"]["maxEvaluations"] =
            self.config.config.routing.allocation_evaluation_limit().into();
        response["quality"]["allocationSearch"]["configuredMaxSplits"] =
            self.config.config.routing.max_splits.into();
        response["quality"]["allocationSearch"]["splitParts"] =
            self.config.config.routing.split_parts.into();
        response["quality"]["allocationSearch"]["refinementDeadlineHit"] =
            refinement_deadline_hit.into();
        response["quality"]["allocationSearch"]["strategy"] = if used_independent_grid {
            "INDEPENDENT_POOL_INTEGER_GRID_DP_V1"
        } else {
            "ORDERED_INTEGER_GRID_V1"
        }
        .into();
        objective_bounds.publish(&mut response["quality"]);
        if let Some(usage) = traversal_usage {
            publish_traversal_budget(&mut response["quality"], usage);
        }
        if let Some(baseline) = single_route_baseline {
            response["quality"]["singleRouteBaseline"] = baseline;
        }
        let shared_basis = shared.publish(&mut response["quality"])?;
        if let Some(mut ranking) = cost_ranking {
            if expires <= now_ms() {
                return Err(err("QUOTE_EXPIRED"));
            }
            if ranking["simulationBudgetExhausted"] == true {
                response["quality"]["budgetExhausted"] = true.into();
            }
            if let Some(comparison) = candidate_costs::disclose(
                &mut response,
                &ranking,
                &plan.context,
                &plan.plan_hash,
                &plan.allocation.sell_amount,
                &plan.allocation.gross_buy_amount,
            )? {
                ranking["solanaSingleRouteComparison"] = comparison;
            }
            candidate_costs::bind_solana_fee(&mut identity, Some(&ranking))?;
            let off_grid = response["quality"]["allocationSearch"]["offGridEvaluations"].is_number();
            response["quality"]["optimalityClaim"] =
                match (ranking["costAdjustmentApplied"] == true, off_grid) {
                    (true, _) => candidate_costs::fee_claim(&ranking, off_grid),
                    (false, true) => "MAXIMUM_RAW_OUTPUT_WITHIN_EVALUATED_ALLOCATIONS",
                    (false, false) => "MAXIMUM_RAW_OUTPUT_WITHIN_EVALUATED_ORDERED_GRID",
                }
                .into();
            response["quality"]["costRanking"] = ranking;
        }
        let mut cached = Cached {
            view: view.clone(),
            plan,
            response: Arc::new(response),
            expires,
            request_hash,
            refresh: refreshable.then(|| quote_refresh::State::new(&self.config)),
            simulation_evidence: None,
            shared_node_evidence: BTreeMap::new(),
            shared_op_evidence: BTreeMap::new(),
            shared_basis,
            quote_verification_evidence: None,
            evm_preparation: None,
        };
        if cached.response["quality"]["sharedSuffix"].is_object() {
            let supported = evm_backend.is_some_and(|backend| {
                backend.supports_shared_suffix(&self.config, &cached.clone().into())
            });
            Arc::make_mut(&mut cached.response)["quality"]["sharedSuffix"]["executionSupported"] = supported.into();
        }
        if cached.response["quality"]["sharedPrefix"].is_object()
            && evm_backend.is_some_and(|backend| {
                backend.supports_shared_prefix(&self.config, &cached.clone().into())
            })
        {
            Arc::make_mut(&mut cached.response)["quality"]["sharedPrefix"]["executionSupported"] = true.into();
        }
        if cached.response["quality"]["sharedDag"].is_object()
            && evm_backend.is_some_and(|backend| {
                backend.supports_shared_dag(&self.config, &cached.clone().into())
            })
        {
            Arc::make_mut(&mut cached.response)["quality"]["sharedDag"]["executionSupported"] = true.into();
        }
        if verified_backend.is_some() || cost_backend.is_some() || !ordered_execution_available {
            let (evidence, replacement) = self
                .finalize_quote_execution(
                    verified_backend,
                    cost_backend.as_ref(),
                    cached.clone().into(),
                    ordered_alternatives,
                    ordered_execution_available,
                    // Preserve the simulation selection's pre-finalization snapshot.
                    Arc::make_mut(&mut cached.response),
                    deadline,
                )
                .await?;
            if let Some(replacement) = replacement {
                let local_simulation::Selection::ExactIn(replacement) = replacement else {
                    return Err(err("CANDIDATE_COST_DISCLOSURE_BINDING"));
                };
                cached.plan = replacement.plan;
                cached.shared_basis.clear();
            }
            cached.quote_verification_evidence = evidence;
        }
        let response = Arc::make_mut(&mut cached.response);
        if verified_solana {
            cached.quote_verification_evidence = Some(solana_simulation::verify_quote(
                self,
                &view,
                &cached.plan.context,
                expires,
                response,
            )?);
        }
        cost_fallback::publish_amount(response, &cached.plan.context.buy_token)?;
        quote_budget::publish(&mut response["quality"]);
        scope.publish(&mut response["quality"]);
        identity["plan_hash"] = cached.plan.plan_hash.clone().into();
        drop(response_time);
        let binding = quote_metrics::Stage::Binding.start();
        execution_binding::publish(&view, &cached.plan.context, response)?;
        let quote_id = quote_verification::bind_quote_id(identity, response)?;
        self.apply_state_policy(
            &view,
            request.state_policy.as_ref(),
            deadline,
            response,
        )
        .await?;
        if let Some(backend) = &cost_backend {
            backend.check_current_prices()?;
        }
        if solana_costs {
            self.check_quote_prices(response)?;
        }
        let response = response.clone();
        drop(binding);
        #[cfg(test)]
        if refreshing {
            if let Some(hook) = &self.refresh_before_publish {
                hook().await?;
            }
        }
        let cache_lock = quote_metrics::Stage::CacheLock.start();
        let cache = self.cache.lock().map_err(|_| err("CACHE_LOCK"))?;
        drop(cache_lock);
        let _publish = quote_metrics::Stage::Publish.start();
        self.check_quote_view(&view, refreshing)?;
        if expires <= now_ms() {
            return Err(err("QUOTE_EXPIRED"));
        }
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let retired = cache_gc::insert_quote(
            cache, quote_id, cached, self.quote_cache_capacity(), &request.chain_key, refreshing,
            |entry| (&entry.view.reference.block.chain_key, entry.expires),
        )?;
        drop(retired);
        if !refreshing {
            state_policy::mark_plan_published();
        }
        Ok(response)
    }
    pub async fn reload_native_prices(&self) -> Result<Value> {
        self.native_publication(None, transaction_economics::PublicationCommand::Reload)
            .await
    }
    async fn native_publication(
        &self,
        chain: Option<&str>,
        command: transaction_economics::PublicationCommand,
    ) -> Result<Value> {
        // Explicit mutation is unavailable on an anonymously configured server.
        if self.config.token.is_empty() {
            return Err(err("NATIVE_VALUATION_RELOAD_AUTH_REQUIRED"));
        }
        let backend = match chain {
            Some(chain) => self.evm_simulation_for(chain),
            None if self.evm_simulations.len() > 1 => {
                return Err(err("NATIVE_VALUATION_CHAIN_REQUIRED"));
            }
            None => self.local_simulation.as_ref().or_else(|| self.evm_simulations.values().next()),
        }
            .cloned()
            .ok_or_else(|| err("NATIVE_VALUATION_NOT_CONFIGURED"))?;
        let chain = &backend.fixture().state_anchor.chain_key;
        let durable = self.config.config.simulation.evm_native_valuation(chain)
            .is_some_and(|valuation| valuation.publication_journal.is_some());
        let permit = backend
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| err("NATIVE_VALUATION_RELOAD_BUSY"))?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let config = self.config.clone();
        let deadline = Instant::now()
            + Duration::from_millis(
                config
                    .config
                    .api
                    .quote_timeout_ms
                    .min(config.config.simulation.timeout_ms),
            );
        let mutates = command.mutates();
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            backend.reload_prices(&config, command, &cancelled, deadline)
        });
        let result = tokio::time::timeout_at(deadline.into(), task)
            .await
            .map_err(|_| {
                if mutates && durable {
                    err("NATIVE_VALUATION_DURABLE_ACK_UNCERTAIN")
                } else {
                    err("NATIVE_VALUATION_RELOAD_TIMEOUT")
                }
            })?
            .map_err(|_| err("NATIVE_VALUATION_RELOAD_FAILED"))??;
        self.logger
            .event("info", "native_valuation_publication", result.clone());
        Ok(result)
    }
    fn check_quote_prices(&self, quote: &Value) -> Result<()> {
        let ranking = &quote["quality"]["costRanking"];
        if ranking["version"] == "xone-solana-candidate-execution-costs/1" {
            if let Some(publication) = solana_valuation::ranked_publication(quote) {
                return solana_valuation::check_publication(&self.config, publication);
            }
            return Ok(());
        }
        if let Some(expected) = transaction_economics::quoted_price_identity(ranking)? {
            let backend = quote["chainKey"].as_str()
                .and_then(|chain| self.evm_simulation_for(chain))
                .ok_or_else(|| err("NATIVE_VALUATION_NOT_CONFIGURED"))?
                .pin_prices()?;
            if backend.price_identity() != Some(expected) {
                return Err(err("NATIVE_VALUATION_QUOTE_PRICE_CHANGED"));
            }
        }
        Ok(())
    }
    pub async fn sync_sources(&self) {
        stream::iter(self.config.config.chains.iter())
            .map(|chain| self.sync_chain(&chain.key, None))
            .buffer_unordered(8)
            .for_each(|()| async {})
            .await;
    }
    async fn sync_chain(&self, chain: &str, next_tick: Option<tokio::time::Instant>) {
        let Some(state) = self.chain_sync.get(chain) else {
            return;
        };
        let Ok(mut suspended) = state.lock.try_lock() else {
            return;
        };
        let previous = std::mem::take(&mut *suspended);
        if self.config.config.journal.transport == "kafka" {
            self.sync_kafka(chain).await;
        } else if let Some(deadline) = next_tick.filter(|_| {
            self.child_sync(chain).is_some()
                && self.same_suspended_owner(chain, state, &previous)
        }) {
            if self.poll_suspended_owner(chain, state, deadline).await {
                *suspended = previous;
            }
        } else if let Some(outcome) = self.sync_http(chain).await {
            match (next_tick, outcome) {
                (Some(deadline), HttpSyncOutcome::Retained(reference)) => {
                    drop(suspended);
                    self.retry_retained_owner(chain, state, deadline, &reference).await;
                }
                (Some(deadline), HttpSyncOutcome::Suspended(lost)) => {
                    if self.child_sync(chain).is_some() {
                        *suspended = lost;
                    }
                    // Manual syncs must not wait for this background timer.
                    drop(suspended);
                    self.retry_suspended_owner(chain, state, deadline).await;
                }
                (None, _) => {}
            }
        }
        self.observe_ready_view(chain);
    }

    fn same_suspended_owner(
        &self,
        chain: &str,
        state: &ChainSync,
        previous: &std::sync::Weak<QuoteView>,
    ) -> bool {
        if previous.strong_count() == 0 || state.applying_barrier.load(Ordering::Acquire)
            || !matches!(self.replica.reorg_pending(chain), Ok(false))
        {
            return false;
        }
        let floor = state.observed_revocation_seq.load(Ordering::Acquire);
        self.replica.diagnostic_view(chain).is_ok_and(|view| {
            let timestamp = view.reference.block.timestamp_ms;
            let now = now_ms();
            !view.is_valid() && previous.ptr_eq(&Arc::downgrade(&view))
                && (floor == 0 || view.reference.journal_seq > floor)
                && check_live_quote_clock(timestamp, now).is_ok()
                && now.saturating_sub(timestamp) <= self.config.config.state_age_ms(chain)
        })
    }

    // This is the regular poll, not another fast retry. Only its baseline
    // request may wait for a Bank. Expiry releases subscribers but must not
    // cancel journal validation or start another request.
    async fn poll_suspended_owner(
        &self,
        chain: &str,
        state: &ChainSync,
        deadline: tokio::time::Instant,
    ) -> bool {
        let journal = &self.config.config.journal;
        let budget = deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut attempt = (bank_wait_ms(budget, journal.request_timeout_ms) > 0)
            .then(|| state.begin_baseline_retry());
        let bank_deadline = attempt.as_ref().map(|_| deadline.into_std());
        let sync = self.sync_source(&journal.source_urls[0], chain, bank_deadline);
        tokio::pin!(sync);
        let result = tokio::select! {
            result = &mut sync => result,
            _ = tokio::time::sleep_until(deadline), if attempt.is_some() => {
                drop(attempt.take());
                sync.await
            }
        };
        match result {
            Ok(()) => {
                if let (Some(attempt), Ok(view)) = (attempt, self.replica.view(chain)) {
                    if tokio::time::Instant::now() < deadline && self.check_view(&view).is_ok() {
                        attempt.published.send_replace(Arc::downgrade(&view));
                    }
                }
                false
            }
            Err(e) => {
                self.replica.suspend(chain);
                self.logger.event(
                    "debug", "state_source_unavailable",
                    json!({"chain_key":chain,"error_code":e.0}),
                );
                e.0 == "OWNER_BASELINE_503"
            }
        }
    }

    fn child_sync(&self, chain: &str) -> Option<&ChainSync> {
        let journal = &self.config.config.journal;
        if chain.starts_with("solana:") && journal.transport == "http-development"
            && journal.source_urls.len() == 1
        {
            self.chain_sync.get(chain)
        } else {
            None
        }
    }

    async fn sync_child_hint(
        &self,
        chain: &str,
        state: &ChainSync,
        next_tick: tokio::time::Instant,
        cooldown: &mut Instant,
    ) {
        let Ok(mut suspended) = state.lock.try_lock() else { return };
        let Some(waiter) = state.live_hints.current() else { return };
        let Ok(view) = self.replica.view(chain) else { return };
        if view.reference != waiter.parent || self.check_view(&view).is_err() {
            return;
        }
        drop(view);
        let now = Instant::now();
        if now < *cooldown || now >= waiter.until || now >= next_tick.into_std()
            || Arc::strong_count(&waiter) == 1
        {
            return;
        }
        *cooldown = now + Duration::from_millis(self.config.config.journal.poll_interval_ms);
        drop(waiter);
        // The scheduled poll takes priority. The single-source sync awaits
        // HTTP only before publication. Cancelling an optional read at the tick
        // says nothing about readiness. Actual failures suspend in sync_http.
        *suspended = std::sync::Weak::new();
        match tokio::time::timeout_at(next_tick, self.sync_http(chain)).await {
            Err(_) => return,
            // Carry this loss only to the regular poll. A child hint must
            // never schedule a second early read.
            Ok(Some(HttpSyncOutcome::Suspended(lost))) => *suspended = lost,
            Ok(Some(HttpSyncOutcome::Retained(_)) | None) => {}
        }
        self.observe_ready_view(chain);
    }

    fn can_retain_view(&self, chain: &str, published: &xone_domain::SnapshotRef) -> bool {
        let Some(state) = self.child_sync(chain) else { return false };
        if state.applying_barrier.load(Ordering::Acquire)
            || !matches!(self.replica.reorg_pending(chain), Ok(false))
        {
            return false;
        }
        let Ok(view) = self.replica.view(chain) else { return false };
        if self.check_view(&view).is_err() || view.reference.block.chain_key != chain {
            return false;
        }
        let current = &view.reference;
        if !publication_matches_view(current, published) {
            return false;
        }
        let floor = state.observed_revocation_seq.load(Ordering::Acquire);
        if floor != 0 && current.journal_seq <= floor {
            return false;
        }
        let now = now_ms();
        check_live_quote_clock(current.block.timestamp_ms, now).is_ok()
            && now.saturating_sub(current.block.timestamp_ms)
                <= self.config.config.state_age_ms(chain)
    }

    async fn retry_retained_owner(
        &self,
        chain: &str,
        state: &ChainSync,
        deadline: tokio::time::Instant,
        reference: &xone_domain::SnapshotRef,
    ) {
        use ring::rand::{SecureRandom, SystemRandom};
        let journal = &self.config.config.journal;
        let [source] = journal.source_urls.as_slice() else {
            return;
        };
        let mut jitter = [0u8];
        if SystemRandom::new().fill(&mut jitter).is_err() {
            return;
        }
        let (delay, _) = self.recovery_delays(chain, jitter[0]);
        let wake = tokio::time::Instant::now() + delay;
        if !self.wait_retained_retry(chain, state, reference, wake, deadline).await {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        let Ok(_guard) = state.lock.try_lock() else {
            return;
        };
        if tokio::time::Instant::now() >= deadline {
            return;
        }
        let Ok(view) = self.replica.view(chain) else { return };
        if view.reference != *reference || self.check_view(&view).is_err() {
            return;
        }
        let mut publication = None;
        let capture = self.child_sync(chain).is_some().then_some(&mut publication);
        let result = tokio::time::timeout_at(
            deadline,
            self.sync_source_with_publication(source, chain, Some(deadline.into_std()), capture),
        ).await;
        let retained = matches!(result, Ok(Err(ref e)) if e.0 == "OWNER_BASELINE_503")
            && publication
                .is_some_and(|publication| self.can_retain_view(chain, &publication));
        if retained {
            if self.retained_hint(chain, state, reference, deadline).is_some() {
                state.live_hints.wake.notify_one();
            }
            self.logger.event(
                "debug", "state_source_retained",
                json!({"chain_key":chain,"reason":"owner_publishing"}),
            );
        } else if let Ok(Err(error)) = &result {
            self.replica.suspend(chain);
            self.logger.event(
                "debug", "state_source_unavailable",
                json!({"chain_key":chain,"error_code":error.0}),
            );
        }
    }

    async fn wait_retained_retry(
        &self,
        chain: &str,
        state: &ChainSync,
        reference: &xone_domain::SnapshotRef,
        wake: tokio::time::Instant,
        deadline: tokio::time::Instant,
    ) -> bool {
        let mut timer = Box::pin(tokio::time::sleep_until(wake.min(deadline)));
        loop {
            if self.retained_hint(chain, state, reference, deadline).is_some() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::select! {
                _ = &mut timer => return wake < deadline,
                _ = state.live_hints.wake.notified() => {}
            }
        }
    }

    fn retained_hint(
        &self,
        chain: &str,
        state: &ChainSync,
        reference: &xone_domain::SnapshotRef,
        deadline: tokio::time::Instant,
    ) -> Option<Arc<ChildRefresh>> {
        let hint = state.live_hints.current()?;
        if hint.parent != *reference
            || hint.until <= Instant::now()
            || tokio::time::Instant::now() >= deadline
            || Arc::strong_count(&hint) <= 1
        {
            return None;
        }
        let view = self.replica.view(chain).ok()?;
        if view.reference != *reference || self.check_view(&view).is_err() {
            return None;
        }
        Some(hint)
    }
    fn fence_journal_batch<'a, 'b>(
        &'a self,
        chain: &str,
        mut kinds: impl Iterator<Item = &'b str>,
    ) -> Option<JournalBatchFence<'a>> {
        let state = self.chain_sync.get(chain)?;
        if !kinds.any(|kind| matches!(kind, "REORG_BEGIN" | "ONLINE_SCOPE_REVOKED")) {
            return None;
        }
        state.applying_barrier.store(true, Ordering::Release);
        Some(JournalBatchFence(&state.applying_barrier))
    }
    async fn sync_http(&self, chain: &str) -> Option<HttpSyncOutcome> {
        let sources = &self.config.config.journal.source_urls;
        let mut suspended_retry = None;
        for source in sources {
            let mut publication = None;
            let capture = self.child_sync(chain).is_some().then_some(&mut publication);
            match self.sync_source_with_publication(source, chain, None, capture).await {
                Ok(()) => return None,
                Err(e) if e.0 == "JOURNAL_PAGE_PENDING" => return None,
                Err(e) => {
                    if sources.len() == 1 && e.0 == "OWNER_BASELINE_503" {
                        if let Some(publication) = publication {
                            if self.can_retain_view(chain, &publication) {
                                self.logger.event(
                                    "debug", "state_source_retained",
                                    json!({"chain_key":chain,"reason":"owner_publishing"}),
                                );
                                return self.replica.view(chain).ok()
                                    .map(|view| HttpSyncOutcome::Retained(view.reference.clone()));
                            }
                        }
                        suspended_retry = self.replica.view(chain).ok()
                            .filter(|view| self.check_view(view).is_ok())
                            .map(|view| Arc::downgrade(&view));
                    }
                    self.logger.event(
                        "debug",
                        "state_source_unavailable",
                        json!({"chain_key":chain,"error_code":e.0}),
                    );
                }
            }
        }
        self.replica.suspend(chain);
        suspended_retry.map(HttpSyncOutcome::Suspended)
    }
    // One recovery opportunity per lost ready view, never per failed poll.
    fn recovery_delays(&self, chain: &str, jitter: u8) -> (Duration, Duration) {
        let config = &self.config.config;
        let interval = Duration::from_millis(config.journal.poll_interval_ms);
        let low = (interval / 4).min(Duration::from_millis(50));
        let initial = if self.child_sync(chain).is_some() {
            // The suspended Solana baseline can wait for the pending Bank at
            // the owner. Limit local jitter to 1/8 of the quote budget so
            // initial view acquisition leaves room for the live HEAD read.
            low.min(Duration::from_millis(config.api.quote_timeout_ms) / 16)
        } else {
            low
        };
        let randomize = |base: Duration| base + base * u32::from(jitter) / 255;
        (randomize(low), randomize(initial))
    }
    async fn retry_suspended_owner(
        &self,
        chain: &str,
        state: &ChainSync,
        deadline: tokio::time::Instant,
    ) {
        use ring::rand::{SecureRandom, SystemRandom};
        let journal = &self.config.config.journal;
        let [source] = journal.source_urls.as_slice() else { return };
        let mut jitter = [0u8];
        if SystemRandom::new().fill(&mut jitter).is_err() {
            return;
        }
        let (delay, initial) = self.recovery_delays(chain, jitter[0]);
        let start = tokio::time::Instant::now();
        let wake = start + delay;
        if wake >= deadline {
            return;
        }
        let attempt = state.begin_baseline_retry();
        let mut accelerated = self.wait_for_retry(chain, state, &attempt, wake, start + initial).await;
        let mut suspended = match state.lock.try_lock() {
            Ok(guard) => guard,
            Err(_) if accelerated => {
                // A concurrent manual sync must not consume the scheduled
                // retry merely because a quote tried to advance its timer.
                accelerated = false;
                tokio::time::sleep_until(wake).await;
                let Ok(guard) = state.lock.try_lock() else { return };
                guard
            }
            Err(_) => return,
        };
        if tokio::time::Instant::now() >= deadline || self.replica.view(chain).is_ok() {
            return;
        }
        // sync_source awaits only HTTP reads, before the synchronous journal
        // application. Cancellation never splits a publication or a barrier.
        let previous = std::mem::take(&mut *suspended);
        let result = tokio::time::timeout_at(
            deadline,
            self.sync_source(source, chain, Some(deadline.into_std())),
        ).await;
        if matches!(&result, Ok(Err(e)) if e.0 == "OWNER_BASELINE_503") {
            *suspended = previous;
        }
        let outcome = match result {
            Ok(Ok(())) => "synced",
            Ok(Err(_)) => "unavailable",
            Err(_) => "deadline",
        };
        if !matches!(result, Ok(Ok(()))) {
            self.replica.suspend(chain);
        } else if let Ok(view) = self.replica.view(chain) {
            // Bind the signal to this exact publication without retaining a
            // quote slot or allowing a later retry to satisfy these waiters.
            attempt.published.send_replace(Arc::downgrade(&view));
        }
        self.logger.event(
            "debug",
            "owner_baseline_retry",
            json!({"chain_key":chain,"delay_ms":delay.as_millis(),"accelerated":accelerated,"outcome":outcome}),
        );
    }
    async fn wait_for_retry(
        &self,
        chain: &str,
        state: &ChainSync,
        attempt: &Arc<BaselineRetry>,
        wake: tokio::time::Instant,
        initial: tokio::time::Instant,
    ) -> bool {
        // The suspended view supplies identity only. sync_source must still
        // validate and install the owner's response under the chain lock.
        if self.child_sync(chain).is_some_and(|s| std::ptr::eq(s, state)) {
            let mut due = tokio::time::Instant::now() >= initial;
            while tokio::time::Instant::now() < wake {
                if due && attempt.has_initial_waiter()
                    && state.active_retry().is_some_and(|active| Arc::ptr_eq(&active, attempt))
                    && state.lock.try_lock().is_ok_and(|previous|
                        self.same_suspended_owner(chain, state, &previous))
                {
                    return true;
                }
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(wake) => return false,
                    _ = attempt.hints.wake.notified() => {}
                    _ = tokio::time::sleep_until(initial), if !due => {
                        due = true;
                        continue;
                    }
                    _ = attempt.demand.notified(), if due => continue,
                }
                let Some(hint) = attempt.hints.current() else { continue };
                let floor = state.observed_revocation_seq.load(Ordering::Acquire);
                if hint.parent.block.chain_key == chain
                    && (floor == 0 || hint.parent.journal_seq > floor)
                    && !state.applying_barrier.load(Ordering::Acquire)
                    && matches!(self.replica.reorg_pending(chain), Ok(false))
                    && self.replica.diagnostic_view(chain).is_ok_and(|view|
                        !view.is_valid() && view.reference == hint.parent)
                    && state.active_retry().is_some_and(|active| Arc::ptr_eq(&active, attempt))
                    && Instant::now() < hint.until
                    && Arc::strong_count(&hint) > 1
                {
                    return true;
                }
            }
        }
        tokio::time::sleep_until(wake).await;
        false
    }
    async fn sync_kafka(&self, chain: &str) {
        let key = chain.to_owned();
        let readers = self.readers.clone();
        let max = self.config.config.journal.kafka.max_tail_records;
        let timeout = Duration::from_millis(self.config.config.journal.request_timeout_ms);
        let poll = tokio::task::spawn_blocking(
            move || -> Result<Option<(Reader, Vec<(Unit, Cursor)>)>> {
                let reader = readers.lock().map_err(|_| err("READER_LOCK"))?.remove(&key);
                let Some(mut reader) = reader else {
                    return Ok(None);
                };
                let deadline = Instant::now() + timeout;
                reader.check_lag(timeout)?;
                let units = drain_kafka_units(max, || {
                    let before = reader.cursor();
                    let unit = reader.poll(Duration::ZERO)?;
                    let cursor = reader.cursor();
                    Ok(KafkaPollStep {
                        unit,
                        progressed: cursor != before,
                        cursor,
                    })
                })?;
                // Until the final broker observation succeeds, this batch is private.
                reader.verify_topic_id(kafka_recovery_remaining(deadline)?)?;
                // Hand the advanced reader back with its unpublished units.
                // A cancelled caller must never retain a cursor past them.
                Ok(Some((reader, units)))
            },
        )
        .await;
        let mut restored = false;
        match poll {
            Ok(Ok(Some((reader, units)))) => {
                let _fence =
                    self.fence_journal_batch(chain, units.iter().map(|(unit, _)| unit.kind.as_str()));
                let mut ok = true;
                for (u, cursor) in units {
                    let reference = u.snapshot.reference.clone();
                    let anchor = match u.kind.as_str() {
                        "ONLINE_BASELINE_COMMIT" => Some("KAFKA_BASELINE"),
                        "REORG_COMMIT" => Some("KAFKA_REORG_COMMIT"),
                        _ => None,
                    };
                    let reanchor_or_barrier = u.kind != "BLOCK_COMMIT";
                    if let Err(e) = apply_kafka_unit(&self.replica, chain, u) {
                        ok = false;
                        self.logger.event(
                            "error",
                            "journal_apply_failed",
                            json!({"chain_key":chain,"error_code":e.0}),
                        );
                        break;
                    }
                    if let Ok(mut applied) = self.applied_cursors.lock() {
                        if reanchor_or_barrier {
                            self.clear_archive_recovery(chain);
                        }
                        if let Some(source) = anchor {
                            self.record_baseline(&reference, source, reference.block.timestamp_ms, 0);
                        }
                        applied.insert(chain.to_owned(), (reference, cursor));
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    if let Ok(mut readers) = self.readers.lock() {
                        readers.insert(chain.to_owned(), reader);
                        restored = true;
                    } else {
                        self.replica.suspend(chain);
                    }
                } else {
                    self.replica.suspend(chain);
                    if let Ok(mut applied) = self.applied_cursors.lock() {
                        applied.remove(chain);
                    }
                }
            }
            Ok(Ok(None)) => self.replica.suspend(chain),
            Ok(Err(error)) => {
                self.replica.suspend(chain);
                self.logger.event(
                    "warn",
                    "kafka_reader_unavailable",
                    json!({"chain_key":chain,"error_code":error.0}),
                );
                if error.0 == "KAFKA_TOPIC_ID_CHANGED" {
                    if let Ok(mut applied) = self.applied_cursors.lock() {
                        applied.remove(chain);
                    }
                    self.clear_archive_recovery(chain);
                    // The per-chain identity remains pinned when this cursor is discarded.
                    return;
                }
            }
            _ => self.replica.suspend(chain),
        }
        if restored {
            return;
        }
        if self.resume_applied_kafka(chain).await.is_ok() {
            return;
        }
        // Both paths validate and align a private checkpoint before installing it.
        // Selecting success lets either source recover while the other is stalled.
        tokio::select! {
            Ok(()) = self.restore_peer_checkpoint(chain) => {},
            true = self.restore_owner_sources(chain) => {},
            else => {},
        }
    }
    fn kafka_topic_id(&self, chain: &str) -> Result<Option<String>> {
        Ok(self
            .chain_sync
            .get(chain)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .kafka_topic_id
            .lock()
            .map_err(|_| err("KAFKA_TOPIC_ID_LOCK"))?
            .clone())
    }

    fn clear_archive_recovery(&self, chain: &str) {
        if let Some(state) = self.chain_sync.get(chain) {
            if let Ok(mut receipt) = state.archive_recovery.lock() {
                *receipt = None;
            }
        }
    }

    async fn restore_owner_sources(&self, chain: &str) -> bool {
        const MAX_IN_FLIGHT_OWNERS: usize = 4;
        // Poll attempts in this task so the losing futures cannot publish after a winner.
        let mut attempts = stream::iter(self.config.config.journal.source_urls.clone())
            .map(|source| {
                let api = self.clone();
                let chain = chain.to_owned();
                async move { api.restore_kafka(&source, &chain).await }
            })
            .buffer_unordered(MAX_IN_FLIGHT_OWNERS);
        while let Some(attempt) = attempts.next().await {
            match attempt {
                Ok(()) => return true,
                Err(e) => self.logger.event(
                    "debug",
                    "kafka_restore_source_unavailable",
                    json!({"chain_key":chain,"error_code":e.0}),
                ),
            }
        }
        false
    }
    async fn resume_applied_kafka(&self, chain: &str) -> Result<()> {
        let (reference, cursor) = self
            .applied_cursors
            .lock()
            .map_err(|_| err("CURSOR_LOCK"))?
            .get(chain)
            .cloned()
            .ok_or_else(|| err("APPLIED_CURSOR_REQUIRED"))?;
        if self.replica.last_reference(chain)?.as_ref() != Some(&reference)
            || self.config.config.journal.kafka.topics.get(chain) != Some(&cursor.topic)
        {
            return Err(err("APPLIED_CURSOR_MISMATCH"));
        }
        if !self.replica.reorg_pending(chain)? {
            let view = self.replica.diagnostic_view(chain)?;
            if view.reference != reference {
                return Err(err("APPLIED_CURSOR_MISMATCH"));
            }
            // Replay through the broker's current watermark before restoring readiness.
            let boot = Bootstrap {
                cursor,
                snapshot: Snapshot {
                    reference,
                    pools: view.pools.to_vec(),
                    source: view.source.clone(),
                    history_gaps: view.history_gaps.clone(),
                    history_gap_archive: view.history_gap_archive.clone(),
                },
            };
            return self
                .restore_kafka_snapshot(chain, boot, "APPLIED_CHECKPOINT_AND_KAFKA", true)
                .await;
        }
        let cfg = self.config.clone();
        let chain_key = chain.to_owned();
        let expected_topic_id = self.kafka_topic_id(chain)?;
        let reader = tokio::task::spawn_blocking(move || {
            let reader = open_kafka_reader(
                &cfg,
                &chain_key,
                &cursor,
                &reference,
                expected_topic_id.as_deref(),
                Duration::from_millis(cfg.config.journal.request_timeout_ms),
            )?;
            if expected_topic_id.is_none() && reader.topic_id().is_some() {
                return Err(err("KAFKA_APPLIED_TOPIC_ID_UNBOUND"));
            }
            Ok::<_, xone_domain::Error>(reader)
        })
        .await
        .map_err(|_| err("KAFKA_READER_TASK"))??;
        self.readers
            .lock()
            .map_err(|_| err("READER_LOCK"))?
            .insert(chain.into(), reader);
        Ok(())
    }
    async fn restore_kafka(&self, source: &str, chain: &str) -> Result<()> {
        if self.config.config.journal.checkpoint_store.is_some() {
            let replay =
                self.replay_remote_checkpoint(source, chain)
                    .await
                    .and_then(|(boot, reader, archive)| {
                        self.activate_recovery(
                            chain,
                            boot,
                            reader,
                            "REMOTE_CHECKPOINT_BOUNDED_REPLAY",
                            archive,
                        )
                    });
            match replay {
                Ok(()) => return Ok(()),
                Err(error) => self.logger.event(
                    "debug",
                    "remote_checkpoint_replay_unavailable",
                    json!({"chain_key":chain,"error_code":error.0}),
                ),
            }
            let result = match self.remote_bootstrap(source, chain).await {
                Ok(boot) => {
                    self.restore_kafka_checkpoint(chain, boot, "REMOTE_CHECKPOINT_AND_KAFKA")
                        .await
                }
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => return Ok(()),
                Err(error) => self.logger.event(
                    "debug",
                    "remote_checkpoint_unavailable",
                    json!({"chain_key":chain,"error_code":error.0}),
                ),
            }
        }
        let boot = self.owner_bootstrap(source, chain).await?;
        let recovery_source = if self.owner_state_control.contains_key(source) {
            "OWNER_STATE_CONTROL_AND_KAFKA"
        } else {
            "OWNER_CHECKPOINT_AND_KAFKA"
        };
        self.restore_kafka_checkpoint(chain, boot, recovery_source)
            .await
    }
    async fn restore_kafka_checkpoint(
        &self,
        chain: &str,
        boot: Bootstrap,
        recovery_source: &'static str,
    ) -> Result<()> {
        self.restore_kafka_snapshot(chain, boot, recovery_source, false)
            .await
    }

    async fn restore_kafka_snapshot(
        &self,
        chain: &str,
        boot: Bootstrap,
        recovery_source: &'static str,
        from_applied: bool,
    ) -> Result<()> {
        if boot.snapshot.reference.block.chain_key != chain
            || self.config.config.journal.kafka.topics.get(chain) != Some(&boot.cursor.topic)
            || boot.cursor.partition != 0
            || boot.cursor.offset < 1
        {
            return Err(err("BOOTSTRAP_CURSOR_IDENTITY"));
        }
        let cfg = self.config.clone();
        let chain_key = chain.to_owned();
        let expected_topic_id = self.kafka_topic_id(chain)?;
        let (boot, reader) = tokio::task::spawn_blocking(move || {
            align_kafka_checkpoint(&cfg, &chain_key, boot, expected_topic_id.as_deref(), from_applied)
        })
        .await
        .map_err(|_| err("KAFKA_READER_TASK"))??;
        self.activate_recovery(chain, boot, reader, recovery_source, None)
    }
    fn activate_recovery(
        &self,
        chain: &str,
        boot: Bootstrap,
        mut reader: Reader,
        recovery_source: &'static str,
        archive: Option<remote_checkpoint::ArchiveRecoveryAttempt>,
    ) -> Result<()> {
        if !self.baseline_is_fresh(chain, boot.snapshot.reference.block.timestamp_ms, now_ms()) {
            return Err(err("BASELINE_TOO_OLD"));
        }
        let mut applied = self
            .applied_cursors
            .lock()
            .map_err(|_| err("CURSOR_LOCK"))?;
        let mut readers = self.readers.lock().map_err(|_| err("READER_LOCK"))?;
        let state = self
            .chain_sync
            .get(chain)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let mut topic_id = state
            .kafka_topic_id
            .lock()
            .map_err(|_| err("KAFKA_TOPIC_ID_LOCK"))?;
        if topic_id
            .as_deref()
            .is_some_and(|id| reader.topic_id() != Some(id))
        {
            return Err(err("KAFKA_TOPIC_ID_CHANGED"));
        }
        let mut receipt = state
            .archive_recovery
            .lock()
            .map_err(|_| err("ARCHIVE_RECOVERY_EVIDENCE_UNAVAILABLE"))?;
        let applied_reference = boot.snapshot.reference.clone();
        self.replica.restore_owner_checkpoint(boot.snapshot)?;
        if let Some((anchor, stamp, bytes)) = reader.take_startup_tail() {
            use xone_kafka_transport::ReplayAnchor;
            let source = match anchor {
                ReplayAnchor::Checkpoint => recovery_source,
                ReplayAnchor::Baseline => "KAFKA_BASELINE",
                ReplayAnchor::Reorg => "KAFKA_REORG_COMMIT",
            };
            self.record_baseline(&applied_reference, source, stamp, bytes);
        } else if let Ok(mut baseline) = state.baseline.lock() {
            *baseline = None;
        }
        *topic_id = reader.topic_id().map(str::to_owned);
        applied.insert(
            chain.into(),
            (applied_reference.clone(), boot.cursor.clone()),
        );
        readers.insert(chain.into(), reader);
        *receipt = archive.and_then(|attempt| {
            attempt.installed(&applied_reference, &boot.cursor, topic_id.as_deref())
        });
        self.logger.event(
            "info",
            "quote_scope_restored",
            json!({"chain_key":chain,"source":recovery_source,"history_independent":true}),
        );
        Ok(())
    }
    async fn fetch(&self, endpoint: StateEndpoint<'_>, path: &str) -> Result<Value> {
        let raw = self.fetch_raw_limited(endpoint, path, self.config.config.journal.max_payload_bytes).await?;
        serde_json::from_slice(&raw)
            .map_err(|_| err("STATE_SOURCE_JSON"))
    }
    async fn fetch_with_publication(
        &self,
        endpoint: StateEndpoint<'_>,
        path: &str,
        publication: Option<&mut Option<xone_domain::SnapshotRef>>,
    ) -> Result<Value> {
        let raw = self.fetch_raw_limited_with_publication(
            endpoint,
            path,
            self.config.config.journal.max_payload_bytes,
            publication,
        ).await?;
        serde_json::from_slice(&raw)
            .map_err(|_| err("STATE_SOURCE_JSON"))
    }
    async fn fetch_raw(&self, source: &str, path: &str) -> Result<Vec<u8>> {
        self.fetch_raw_limited(
            StateEndpoint::Owner(source),
            path,
            self.config.config.journal.max_payload_bytes,
        )
        .await
    }
    async fn fetch_raw_limited(
        &self,
        endpoint: StateEndpoint<'_>,
        path: &str,
        limit: usize,
    ) -> Result<Vec<u8>> {
        self.fetch_raw_limited_with_publication(endpoint, path, limit, None).await
    }
    async fn fetch_raw_limited_with_publication(
        &self,
        endpoint: StateEndpoint<'_>,
        path: &str,
        limit: usize,
        publication: Option<&mut Option<xone_domain::SnapshotRef>>,
    ) -> Result<Vec<u8>> {
        let journal = &self.config.config.journal;
        let baseline = matches!(endpoint, StateEndpoint::OwnerBaseline(..));
        let bank_deadline = match endpoint {
            StateEndpoint::OwnerBaseline(base, Some(deadline)) | StateEndpoint::OwnerHead(base, deadline)
                if (!baseline || journal.transport == "http-development")
                    && journal.source_urls.len() == 1 && journal.source_urls[0] == base
                    && path.strip_prefix(base.trim_end_matches('/')).is_some_and(|suffix|
                        suffix.starts_with("/internal/chains/solana:")) => Some(deadline),
            _ => None,
        };
        let (client, token) = match endpoint {
            StateEndpoint::Owner(base) | StateEndpoint::OwnerBaseline(base, _) | StateEndpoint::OwnerHead(base, _)
                if self.owner_tls_client.is_some() => {
                if !journal.source_urls.iter().any(|url| url == base)
                    || !state_url_in_scope(path, base)
                {
                    return Err(err("STATE_SOURCE_TLS_SCOPE"));
                }
                (
                    self.owner_tls_client.as_ref(),
                    journal.source_auth_tokens.get(base),
                )
            }
            StateEndpoint::Peer(base) => {
                if !journal.checkpoint_peer_urls.iter().any(|url| url == base)
                    || !state_url_in_scope(path, base)
                {
                    return Err(err("STATE_PEER_SCOPE"));
                }
                match &self.checkpoint_peer_tls_client {
                    Some(client) => (
                        Some(client),
                        journal.checkpoint_peer_auth_tokens.get(base),
                    ),
                    None => (None, journal.source_auth_tokens.get(base)),
                }
            }
            StateEndpoint::Owner(_) | StateEndpoint::OwnerBaseline(..) | StateEndpoint::OwnerHead(..) => {
                let token = journal
                    .source_auth_tokens
                    .iter()
                    .filter(|(base, _)| {
                        path.strip_prefix(base.trim_end_matches('/'))
                            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('/'))
                    })
                    .max_by_key(|(base, _)| base.trim_end_matches('/').len())
                    .map(|(_, token)| token);
                (None, token)
            }
        };
        let client = match client {
            Some(client) => client.clone(),
            None => reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_millis(journal.request_timeout_ms))
                .build()
                .map_err(|_| err("STATE_CLIENT_CONFIG"))?,
        };
        let mut request = client.get(path);
        if let Some(deadline) = bank_deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if matches!(endpoint, StateEndpoint::OwnerHead(..)) {
                let budget_ms = remaining
                    .min(Duration::from_millis(journal.request_timeout_ms))
                    .as_millis() as u64;
                if budget_ms > 0 {
                    request = request.header("x-xone-head-budget-ms", budget_ms.to_string());
                }
            }
            let ms = if matches!(endpoint, StateEndpoint::OwnerHead(..)) {
                owner_head_bank_wait_ms(remaining, journal.request_timeout_ms)
            } else {
                bank_wait_ms(remaining, journal.request_timeout_ms)
            };
            if ms > 0 {
                request = request.header("x-xone-wait-bank-ms", ms.to_string());
            }
        }
        let request = match token {
            Some(token) if !token.is_empty() => request.bearer_auth(token),
            _ => request,
        };
        #[cfg(test)]
        if let Some(owner) = &self.owner_fixture {
            return owner(request.build().unwrap());
        }
        let mut response = request
            .send()
            .await
            .map_err(|_| err("STATE_SOURCE_NETWORK"))?;
        if baseline && response.status() == StatusCode::SERVICE_UNAVAILABLE {
            let mut body = Vec::new();
            let body_ok = if response.content_length().is_some_and(|n| n > 4096) {
                false
            } else {
                let mut ok = true;
                loop {
                    match response.chunk().await {
                        Ok(Some(chunk)) => {
                            if body.len().saturating_add(chunk.len()) > 4096 {
                                ok = false;
                                break;
                            }
                            body.extend(chunk);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            ok = false;
                            break;
                        }
                    }
                }
                ok
            };
            if body_ok {
                if let (Some(slot), Some(publication)) =
                    (publication, parse_baseline_publication(&body))
                {
                    *slot = Some(publication);
                }
            }
            return Err(err("OWNER_BASELINE_503"));
        }
        if !response.status().is_success() {
            return Err(err("STATE_SOURCE_STATUS"));
        }
        if response.content_length().is_some_and(|n| n > limit as u64) {
            return Err(err("STATE_SOURCE_LIMIT"));
        }
        let mut b = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| err("STATE_SOURCE_NETWORK"))?
        {
            if b.len().saturating_add(chunk.len()) > limit {
                return Err(err("STATE_SOURCE_LIMIT"));
            }
            b.extend(chunk);
        }
        Ok(b)
    }
    async fn owner_journal_page<'a>(
        &'a self, source: &str, chain: &str, after: u64, sync: &ChainSync,
    ) -> Result<(Vec<Record>, Option<JournalBatchFence<'a>>)> {
        let records: Vec<Record> = serde_json::from_value(
            self.fetch(StateEndpoint::Owner(source), &format!(
                "{source}/internal/chains/{chain}/journal?after={after}"
            ))
            .await?,
        )
        .map_err(|_| err("JOURNAL_SCHEMA"))?;
        let fence =
            self.fence_journal_batch(chain, records.iter().map(|record| record.kind.as_str()));
        if records.iter().any(|record| record.reference.block.chain_key != chain) {
            self.replica.suspend(chain);
            return Err(err("STATE_SOURCE_WRONG_CHAIN"));
        }
        if fence.is_some() {
            let owner = self.config.config.chains.iter().find(|item| item.key == chain)
                .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
            for barrier in records.iter().filter(|record| matches!(
                record.kind.as_str(), "REORG_BEGIN" | "ONLINE_SCOPE_REVOKED"
            )) {
                barrier.validate_payload()?;
                Snapshot {
                    reference: barrier.reference.clone(),
                    pools: barrier.pools.clone(),
                    source: String::new(),
                    history_gaps: Vec::new(),
                    history_gap_archive: None,
                }.validate(&owner.owner_service, owner.assignment_version)?;
                sync.observed_revocation_seq.fetch_max(barrier.reference.journal_seq, Ordering::AcqRel);
            }
        }
        Ok((records, fence))
    }

    fn validate_solana_owner_records(
        &self,
        chain: &str,
        previous: &mut xone_domain::SnapshotRef,
        records: &[Record],
        target: u64,
        snapshot: &Snapshot,
        targets: &mut BTreeMap<u64, (xone_domain::SnapshotRef, String)>,
    ) -> Result<Option<xone_domain::SnapshotRef>> {
        let owner = self.config.config.chains.iter().find(|item| item.key == chain)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        for record in records {
            let seq = record.reference.journal_seq;
            if seq > target {
                break;
            }
            check_journal_quote_clock(&record.kind, record.reference.block.timestamp_ms)?;
            if record.kind != "BLOCK_COMMIT" {
                return Err(err("RECORD_KIND_NOT_ONLINE"));
            }
            if let Some((expected_reference, expected_pools_hash)) = targets.remove(&seq) {
                if record.reference != expected_reference
                    || hash(&record.pools)? != expected_pools_hash
                {
                    return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                }
            }
            if seq != previous.journal_seq.checked_add(1).ok_or_else(|| err("SEQUENCE_OVERFLOW"))? {
                return Err(err("JOURNAL_SEQUENCE_GAP"));
            }
            record.validate_payload()?;
            Snapshot::validate_scope(
                &record.reference,
                &record.pools,
                &owner.owner_service,
                owner.assignment_version,
            )?;
            let next = &record.reference;
            if next.block.chain_key != chain
                || next.canonical_epoch != previous.canonical_epoch
                || next.scope_hash != previous.scope_hash
                || next.adapter_set_hash != previous.adapter_set_hash
                || !next.block.extends(&previous.block)
            {
                return Err(err("BLOCK_CONTINUITY"));
            }
            if next.online_generation != previous.online_generation {
                return Err(err("GENERATION_MISMATCH"));
            }
            if next.writer_epoch < previous.writer_epoch {
                return Err(err("WRITER_FENCED"));
            }
            if next.writer_epoch != previous.writer_epoch {
                return Err(err("BLOCK_CONTINUITY"));
            }
            if seq == target {
                if record.reference != snapshot.reference || record.pools != snapshot.pools {
                    return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                }
                return Ok(Some(record.reference.clone()));
            }
            *previous = record.reference.clone();
        }
        Ok(None)
    }
    async fn sync_source(&self, source: &str, chain: &str, retry_deadline: Option<Instant>) -> Result<()> {
        self.sync_source_with_publication(source, chain, retry_deadline, None).await
    }
    async fn sync_source_with_publication(
        &self,
        source: &str,
        chain: &str,
        retry_deadline: Option<Instant>,
        publication: Option<&mut Option<xone_domain::SnapshotRef>>,
    ) -> Result<()> {
        let sync = self.chain_sync.get(chain).ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        self.sync_owner_source(source, chain, retry_deadline, sync, publication).await?;
        // A successful alternate source supersedes the previous private cursor.
        sync.owner_replay.lock().map_err(|_| err("STATE_LOCK_POISONED"))?.take();
        sync.solana_owner_replay.lock().map_err(|_| err("STATE_LOCK_POISONED"))?.take();
        Ok(())
    }
    async fn sync_owner_source(
        &self,
        source: &str,
        chain: &str,
        retry_deadline: Option<Instant>,
        sync: &ChainSync,
        publication: Option<&mut Option<xone_domain::SnapshotRef>>,
    ) -> Result<()> {
        // Failed probes of earlier owners must not drain the fallback's progress.
        let pending = sync.owner_replay.lock().map_err(|_| err("STATE_LOCK_POISONED"))?
            .take_if(|p| p.source == source);
        let solana_pending = sync
            .solana_owner_replay
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .take_if(|p| p.source == source);
        let deferred = match &pending {
            Some(p) if p.journal.resumes(&self.replica.diagnostic_view(chain)?) && p.defer_baseline()? => {
                Some(&p.pinned)
            }
            _ => None,
        };
        let snapshot: Snapshot = match deferred {
            Some(pinned) => pinned.clone(),
            None => serde_json::from_value(
                self.fetch_with_publication(
                    StateEndpoint::OwnerBaseline(source, retry_deadline),
                    &format!("{source}/internal/chains/{chain}/baseline"),
                    publication,
                ).await?,
            )
            .map_err(|_| err("BASELINE_SCHEMA"))?,
        };
        if snapshot.reference.block.chain_key != chain {
            return Err(err("STATE_SOURCE_WRONG_CHAIN"));
        }
        let check_checkpoint_floor = |reference: &xone_domain::SnapshotRef| {
            let floor = sync.observed_revocation_seq.load(Ordering::Acquire);
            if floor != 0 && reference.journal_seq <= floor {
                return Err(err("REANCHOR_REQUIRED"));
            }
            Ok(())
        };
        let deferred = deferred.is_some();
        if !deferred && !self.baseline_is_fresh(chain, snapshot.reference.block.timestamp_ms, now_ms()) {
            return Err(err("BASELINE_TOO_OLD"));
        }
        let install = |snapshot: Snapshot, checkpoint: bool| {
            let anchor = snapshot.reference.clone();
            if checkpoint {
                self.replica.restore_owner_checkpoint(snapshot)?;
            } else {
                self.replica.install_baseline(snapshot)?;
            }
            self.record_baseline(&anchor, "OWNER_HTTP_CHECKPOINT", anchor.block.timestamp_ms, 0);
            Ok(())
        };
        match self.replica.last_reference(chain)? {
            None => {
                check_checkpoint_floor(&snapshot.reference)?;
                install(snapshot, false)
            }
            Some(reference) => {
                if snapshot.reference.online_generation > reference.online_generation {
                    check_checkpoint_floor(&snapshot.reference)?;
                    return install(snapshot, false);
                }
                if snapshot.reference.online_generation < reference.online_generation
                    || snapshot.reference.journal_seq < reference.journal_seq
                {
                    return Err(err("STALE_BASELINE"));
                }
                if snapshot.reference.journal_seq == reference.journal_seq {
                    if pending.is_some() {
                        return Err(err("STALE_BASELINE"));
                    }
                    check_checkpoint_floor(&snapshot.reference)?;
                    if self.replica.view(chain).is_err() {
                        return install(snapshot, true);
                    }
                    return self.replica.restore_owner_checkpoint(snapshot);
                }
                let mut replay = pending;
                if let Some(p) = &replay {
                    if !p.journal.resumes(&self.replica.diagnostic_view(chain)?) {
                        replay = None;
                    } else if snapshot.reference.journal_seq < p.pinned.reference.journal_seq {
                        return Err(err("STALE_BASELINE"));
                    } else if snapshot.reference.journal_seq == p.pinned.reference.journal_seq
                        && (snapshot.reference != p.pinned.reference
                            || snapshot.pools != p.pinned.pools)
                    {
                        return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                    }
                }
                let current_view = self.replica.diagnostic_view(chain)?;
                let solana_pending = solana_pending
                    .filter(|progress| progress.origin.ptr_eq(&Arc::downgrade(&current_view)));
                let after = replay
                    .as_ref()
                    .map(|p| p.journal.cursor())
                    .transpose()?
                    .or_else(|| solana_pending.as_ref().map(|p| p.cursor))
                    .unwrap_or(reference.journal_seq);
                let (mut records, mut fence) =
                    self.owner_journal_page(source, chain, after, sync).await?;
                let target = snapshot.reference.journal_seq;
                let ordinary = fence.is_none() && !self.replica.reorg_pending(chain)?;
                let has_solana_block = chain.starts_with("solana:")
                    && records.iter().any(|record| record.kind == "BLOCK_COMMIT");
                if has_solana_block && fence.is_some() && replay.is_none() {
                    self.replica.suspend(chain);
                    return Err(err("REANCHOR_REQUIRED"));
                }
                // Solana HTTP records do not carry Bank evidence. Validate the
                // journal as a chain of continuity proofs and publish only the
                // complete baseline snapshot at its target cursor.
                if chain.starts_with("solana:")
                    && replay.is_none()
                    && ordinary
                    && target > reference.journal_seq
                    && has_solana_block
                {
                    let mut targets = solana_pending
                        .as_ref()
                        .map(|progress| progress.targets.clone())
                        .unwrap_or_default();
                    if let Some(progress) = &solana_pending {
                        if snapshot.reference.journal_seq < progress.cursor {
                            return Err(err("STALE_BASELINE"));
                        }
                        if targets
                            .keys()
                            .next_back()
                            .is_some_and(|sequence| snapshot.reference.journal_seq < *sequence)
                        {
                            return Err(err("STALE_BASELINE"));
                        }
                    }
                    if let Some((expected_reference, expected_pools_hash)) =
                        targets.get(&snapshot.reference.journal_seq)
                    {
                        let snapshot_pools_hash = hash(&snapshot.pools)?;
                        if expected_reference != &snapshot.reference
                            || expected_pools_hash != &snapshot_pools_hash
                        {
                            self.replica.suspend(chain);
                            return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                        }
                    }
                    if snapshot.history_gaps != self.replica.diagnostic_view(chain)?.history_gaps
                        || snapshot.history_gap_archive
                            != self.replica.diagnostic_view(chain)?.history_gap_archive
                    {
                        self.replica.suspend(chain);
                        return Err(err("SOLANA_BLOCK_HISTORY_MISMATCH"));
                    }
                    let old_source = &self.replica.diagnostic_view(chain)?.source;
                    if snapshot.source.trim().is_empty() || snapshot.source == *old_source {
                        self.replica.suspend(chain);
                        return Err(err("SOLANA_BLOCK_SOURCE_MISMATCH"));
                    }
                    if let Err(error) = check_checkpoint_floor(&snapshot.reference) {
                        self.replica.suspend(chain);
                        return Err(error);
                    }
                    let mut cursor = after;
                    let mut proof_reference = solana_pending
                        .as_ref()
                        .map(|progress| progress.proof_reference.clone())
                        .unwrap_or_else(|| reference.clone());
                    let mut pages = 0;
                    loop {
                        pages += 1;
                        if fence.is_some() {
                            self.replica.suspend(chain);
                            return Err(err("REANCHOR_REQUIRED"));
                        }
                        let checked = match self.validate_solana_owner_records(
                            chain,
                            &mut proof_reference,
                            &records,
                            target,
                            &snapshot,
                            &mut targets,
                        ) {
                            Ok(checked) => checked,
                            Err(error) => {
                                self.replica.suspend(chain);
                                return Err(error);
                            }
                        };
                        if checked.is_some() {
                            if !targets.is_empty() {
                                return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                            }
                            if !self.baseline_is_fresh(
                                chain,
                                snapshot.reference.block.timestamp_ms,
                                now_ms(),
                            ) {
                                return Err(err("BASELINE_TOO_OLD"));
                            }
                            if let Some(current) = self.replica.last_reference(chain)? {
                                if current != reference {
                                    return Err(err("STALE_BASELINE"));
                                }
                            }
                            let anchor = snapshot.reference.clone();
                            // HTTP Records do not carry Bank source or gap evidence, so the
                            // complete baseline is the only safe publication unit here.
                            let install = if snapshot.reference.journal_seq
                                == reference.journal_seq.checked_add(1).ok_or_else(|| err("SEQUENCE_OVERFLOW"))?
                                && current_view.is_valid()
                            {
                                self.replica.apply_journal_snapshot(
                                    "BLOCK_COMMIT".into(),
                                    snapshot,
                                    None,
                                )
                            } else {
                                self.replica.restore_owner_checkpoint(snapshot)
                            };
                            if let Err(error) = install {
                                self.replica.suspend(chain);
                                return Err(error);
                            }
                            self.record_baseline(
                                &anchor,
                                "OWNER_HTTP_CHECKPOINT",
                                anchor.block.timestamp_ms,
                                0,
                            );
                            return Ok(());
                        }
                        let next = records
                            .iter()
                            .map(|record| record.reference.journal_seq)
                            .filter(|seq| *seq > cursor && *seq <= target)
                            .max();
                        let Some(next) = next else {
                            return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                        };
                        cursor = next;
                        if pages == OWNER_PAGES_PER_POLL {
                            if target > cursor {
                                let origin = Arc::downgrade(&current_view);
                                targets.insert(
                                    target,
                                    (snapshot.reference.clone(), hash(&snapshot.pools)?),
                                );
                                *sync
                                    .solana_owner_replay
                                    .lock()
                                    .map_err(|_| err("STATE_LOCK_POISONED"))? =
                                    Some(SolanaOwnerReplay {
                                        source: source.to_owned(),
                                        origin,
                                        cursor,
                                        proof_reference,
                                        targets,
                                    });
                                return Err(err("JOURNAL_PAGE_PENDING"));
                            }
                        }
                        (records, fence) =
                            self.owner_journal_page(source, chain, cursor, sync).await?;
                        if records.is_empty() {
                            return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                        }
                    }
                }
                if ordinary {
                    // Reject conflicting copies before moving the real cursor.
                    // Otherwise a retry at the target would only fetch a baseline.
                    for record in &records {
                        if record.reference.journal_seq == target
                            && (record.reference != snapshot.reference || record.pools != snapshot.pools)
                        {
                            self.replica.suspend(chain);
                            return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                        }
                    }
                }
                let mut checkpoint = if replay.is_some()
                    || (ordinary && !self.replica.diagnostic_view(chain)?.is_valid())
                {
                    let mut progress = match replay {
                        Some(progress) => progress,
                        None => OwnerReplay {
                            source: source.to_owned(),
                            journal: self.replica.begin_owner_journal(chain)?,
                            pinned: snapshot.clone(),
                            targets: BTreeMap::new(),
                        },
                    };
                    if target > progress.pinned.reference.journal_seq {
                        let prior = &progress.pinned;
                        progress.targets.insert(prior.reference.journal_seq, (
                            prior.reference.clone(), xone_domain::hash(&prior.pools)?,
                        ));
                        progress.pinned = snapshot.clone();
                    }
                    let mut pages = 0;
                    loop {
                        pages += 1;
                        check_checkpoint_floor(&snapshot.reference)?;
                        let before = progress.journal.cursor()?;
                        let end = records.iter().position(|r| r.reference.journal_seq > target)
                            .unwrap_or(records.len());
                        let complete = end > 0 && records[end - 1].reference.journal_seq == target;
                        if !complete && (end < records.len() || end < OWNER_PAGE_SIZE) {
                            return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                        }
                        for record in records.drain(..end) {
                            let seq = record.reference.journal_seq;
                            if seq == target && (record.reference != snapshot.reference || record.pools != snapshot.pools) {
                                return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                            }
                            if let Some((reference, digest)) = progress.targets.remove(&seq) {
                                // apply below verifies payload_hash against the actual pool bytes.
                                if record.reference != reference || record.payload_hash != digest {
                                    return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                                }
                            }
                            check_journal_quote_clock(&record.kind, record.reference.block.timestamp_ms)?;
                            progress.journal.apply(record)?;
                        }
                        if complete {
                            break;
                        }
                        let cursor = progress.journal.cursor()?;
                        if cursor <= before {
                            return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                        }
                        if pages == OWNER_PAGES_PER_POLL {
                            *sync.owner_replay.lock().map_err(|_| err("STATE_LOCK_POISONED"))? = Some(progress);
                            return Err(err("JOURNAL_PAGE_PENDING"));
                        }
                        drop(fence);
                        (records, fence) = self.owner_journal_page(source, chain, cursor, sync).await?;
                    }
                    if !progress.targets.is_empty() || deferred {
                        return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                    }
                    if !self.baseline_is_fresh(chain, snapshot.reference.block.timestamp_ms, now_ms()) {
                        return Err(err("BASELINE_TOO_OLD"));
                    }
                    let anchor = snapshot.reference.clone();
                    self.replica.restore_owner_journal(snapshot, progress.journal)?;
                    self.record_baseline(&anchor, "OWNER_HTTP_CHECKPOINT", anchor.block.timestamp_ms, 0);
                    None
                } else {
                    Some(snapshot)
                };
                for record in records {
                    if let Some(expected) = &checkpoint {
                        if record.reference.journal_seq > target {
                            self.replica.suspend(chain);
                            return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                        }
                        if !ordinary && record.reference.journal_seq == target
                            && (record.reference != expected.reference || record.pools != expected.pools)
                        {
                            self.replica.suspend(chain);
                            return Err(err("SNAPSHOT_CONTENT_CONFLICT"));
                        }
                    }
                    let at_checkpoint = record.reference.journal_seq == target;
                    let reorg = (record.kind == "REORG_COMMIT").then(|| record.reference.clone());
                    let result = check_journal_quote_clock(&record.kind, record.reference.block.timestamp_ms)
                        .and_then(|()| self.replica.apply(record));
                    if let Err(e) = result {
                        self.replica.suspend(chain);
                        return Err(e);
                    }
                    if let Some(anchor) = reorg {
                        self.record_baseline(&anchor, "OWNER_HTTP_REORG_COMMIT", anchor.block.timestamp_ms, 0);
                    }
                    if at_checkpoint {
                        if let Some(snapshot) = checkpoint.take() {
                            self.replica.restore_owner_checkpoint(snapshot)?;
                        }
                    }
                }
                if checkpoint.is_some() {
                    if fence.is_some() {
                        self.replica.suspend(chain);
                    }
                    return Err(err("JOURNAL_INCOMPLETE_TAIL"));
                }
                let floor = sync.observed_revocation_seq.load(Ordering::Acquire);
                if self.replica.last_reference(chain)?.is_none_or(|view| view.journal_seq < floor) {
                    return Err(err("REANCHOR_REQUIRED"));
                }
                Ok(())
            }
        }
    }
}
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}
const RATE_WINDOW_MS: u64 = 60_000;

fn quota_retry_after_secs(now_ms: u64) -> u64 {
    (RATE_WINDOW_MS - now_ms % RATE_WINDOW_MS).div_ceil(1_000)
}

#[derive(Debug)]
struct HttpError {
    status: StatusCode,
    body: Value,
    quota_retry_after_secs: Option<u64>,
}

impl HttpError {
    fn new(status: StatusCode, body: Value) -> Self {
        Self {
            status,
            body,
            quota_retry_after_secs: None,
        }
    }
}

impl IntoResponse for HttpError {
    fn into_response(self) -> axum::response::Response {
        quote_trace::record_error(&self.body);
        let mut response = (self.status, Json(self.body)).into_response();
        if self.status == StatusCode::TOO_MANY_REQUESTS {
            // Busy workers and permits have no fixed reset time.
            let seconds = self.quota_retry_after_secs.unwrap_or(1);
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, seconds.into());
        }
        response
    }
}

fn failure(e: xone_domain::Error) -> HttpError {
    let status = match e.0.as_str() {
        "UNAUTHORIZED" => StatusCode::UNAUTHORIZED,
        "TENANT_POLICY_DENIED" => StatusCode::FORBIDDEN,
        "NATIVE_VALUATION_CHAIN_REQUIRED" => StatusCode::BAD_REQUEST,
        "NATIVE_VALUATION_PUBLICATION_PRECONDITION" => StatusCode::CONFLICT,
        "RATE_LIMITED" => StatusCode::TOO_MANY_REQUESTS,
        "CHAIN_NOT_READY"
        | "QUOTE_VIEW_BUDGET_EXHAUSTED"
        | "STATE_TOO_OLD"
        | "STATE_CLOCK_SKEW"
        | "QUOTE_HEAD_UNAVAILABLE"
        | "PREPARATION_BLOCK_UNAVAILABLE"
        | "BASE_RECEIPT_WITNESS_CONFIG"
        | "LFJ_RECEIPT_WITNESS_CONFIG"
        | "PANCAKE_RECEIPT_WITNESS_CONFIG"
        | "CHECKPOINT_PEER_UNAVAILABLE"
        | "ARCHIVE_RECOVERY_EVIDENCE_UNAVAILABLE"
        | "NATIVE_VALUATION_DURABLE_UNAVAILABLE"
        | "NATIVE_VALUATION_DURABLE_ACK_UNCERTAIN"
        | "PRICE_PUBLICATION_JOURNAL_COMMIT_UNCERTAIN"
        | "PRICE_PUBLICATION_JOURNAL_REPLACED" => StatusCode::SERVICE_UNAVAILABLE,
        "BUDGET_EXHAUSTED" | "TRAVERSAL_BUDGET_EXHAUSTED" => StatusCode::GATEWAY_TIMEOUT,
        "SNAPSHOT_REORGED"
        | "QUOTE_VIEW_POLICY_MISMATCH"
        | "QUOTE_EVIDENCE_CONFLICT"
        | "RECEIPT_JOURNAL_CONFLICT"
        | "POOL_ID_AMBIGUOUS"
        | "QUOTE_EXPIRED"
        | "QUOTE_STATE_CHANGED"
        | "QUOTE_CLOCK_CHANGED"
        | "PREPARATION_BLOCK_CONFLICT"
        | "PREPARATION_ANCESTRY_LIMIT"
        | "NATIVE_VALUATION_QUOTE_PRICE_CHANGED"
        | "NATIVE_VALUATION_REVISION_ROLLBACK_OR_CONFLICT"
        | "PREPARATION_PROGRAM_CHANGED" => StatusCode::CONFLICT,
        "BASE_V3_SPLIT_SIGNED_MISMATCH"
        | "V3_SIGNED_MISMATCH"
        | "LFJ_SINGLE_SIGNED_MISMATCH"
        | "LFJ_V3_SIGNED_MISMATCH"
        | "LFJ_FEE_LIMIT"
        | "LFJ_NONCE_EXHAUSTED"
        | "LFJ_GAS_UNAVAILABLE"
        | "LFJ_FUNDING_REQUIRED"
        | "BASE_V3_SPLIT_FUNDING_REQUIRED"
        | "BASE_V3_SPLIT_BINDING_MISMATCH"
        | "LFJ_RECEIPT_BINDING_MISMATCH"
        | "INDEPENDENT_SIMULATION_UNAVAILABLE"
        | "SIMULATION_FAILED"
        | "EXECUTION_SELECTION_HASH_MISMATCH"
        | "EXECUTION_ADAPTER_UNSUPPORTED"
        | "PREPARATION_RPC_NOT_CONFIGURED"
        | "PREPARATION_SINGLE_POOL_ONLY"
        | "PREPARATION_ACCOUNT_INVALID"
        | "RAYCLMM_POSITION_INVALID"
        | "RAYCLMM_POSITION_PAYER_INVALID"
        | "RAYCLMM_POSITION_POOL_IDENTITY"
        | "RAYCLMM_POSITION_TICKS"
        | "RAYCLMM_POSITION_NOT_APPROVED"
        | "RAYCLMM_POSITION_FEE_OVERFLOW"
        | "RAYCLMM_POSITION_OWED_OVERFLOW"
        | "RAYCLMM_POSITION_REWARD_LEDGER"
        | "RAYCLMM_POSITION_SETTLEMENT_BALANCE"
        | "RAYCLMM_REWARD_ACCOUNT_COUNT"
        | "RAYCLMM_REWARD_ACCOUNT_INVALID"
        | "RAYCLMM_REWARD_MINT_UNSUPPORTED"
        | "RAYCLMM_REWARD_VAULT_INVALID"
        | "PREPARATION_TRANSACTION_TOO_LARGE"
        | "PREPARATION_CREATE_REQUIRES_ATA"
        | "PREPARATION_CREATE_TOKEN2022_UNSUPPORTED"
        | "PREPARATION_WRAP_REQUIRES_WSOL"
        | "PREPARATION_REFUND_REQUIRES_TEMP_SOURCE"
        | "PREPARATION_UNWRAP_CONTEXT_UNSUPPORTED"
        | "PREPARATION_TEMP_ACCOUNT_OCCUPIED"
        | "PREPARATION_TEMP_ACCOUNT_NOT_CLOSED"
        | "PREPARATION_SIMULATION_FAILED"
        | "SBF_BANK_NOT_COVERED"
        | "SBF_BANK_AMBIGUOUS"
        | "SBF_RUNTIME_NOT_CONFIGURED"
        | "SBF_PREPARATION_INVALID"
        | "SBF_SIMULATION_TIMEOUT"
        | "SBF_TRANSACTION_FAILED"
        | "SBF_AMOUNT_MISMATCH"
        | "PREPARATION_QUOTE_MISMATCH"
        | "PREPARATION_OPTIONS_UNSUPPORTED"
        | "PREPARATION_QUOTE_INVALID"
        | "PREPARATION_SIMULATION_FEE_MISMATCH"
        | "EVM_PANCAKE_V3_ROUTER_NATIVE_BALANCE"
        | "EVM_PANCAKE_V3_SETTLEMENT_MISMATCH"
        | "PANCAKE_LM_POOL_UNSUPPORTED"
        | "PREPARATION_SIMULATION_AMOUNT_MISMATCH" => StatusCode::UNPROCESSABLE_ENTITY,
        code if code.starts_with("EVM_RPC_")
            || code.starts_with("EVM_NODE_RECEIPT_")
            || code.starts_with("PREPARATION_EVM_")
            || code.starts_with("EVM_PREPARATION_") =>
        {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        "PREPARATION_NOT_FOUND" | "RECEIPT_NOT_FOUND" | "CHAIN_NOT_FOUND" | "POOL_NOT_FOUND" => StatusCode::NOT_FOUND,
        "SUBMISSION_BUSY" | "SBF_SIMULATION_BUSY" => StatusCode::TOO_MANY_REQUESTS,
        "RECEIPT_JOURNAL_LIMIT" => StatusCode::INSUFFICIENT_STORAGE,
        code if code.starts_with("SIGNED_")
            || code.starts_with("WALLET_")
            || code.starts_with("TRANSACTION_")
            || code.starts_with("RECEIPT_")
            || code == "INDEPENDENT_SIMULATION_REQUIRED"
            || code.starts_with("SBF_") =>
        {
            StatusCode::UNPROCESSABLE_ENTITY
        }
        "NO_ROUTE" => StatusCode::NOT_FOUND,
        _ => StatusCode::BAD_REQUEST,
    };
    HttpError::new(status, json!({"error":e.0}))
}
async fn quote(
    State(api): State<Api>,
    headers: HeaderMap,
    body: Bytes,
) -> std::result::Result<Json<Value>, HttpError> {
    quote_metrics::respond(
        &api, &headers, &body, quote_metrics::Endpoint::ExactIn,
        |r: &QuoteRequest| (&r.chain_key, &r.kind, &r.verification, r.constraints.as_ref()),
        |request, admission| respond_exact_in(&api, request, admission),
    ).await
}

fn public_quote_error(error: xone_domain::Error) -> xone_domain::Error {
    if exact_out::missing_state(&error) {
        err("NO_ROUTE")
    } else {
        error
    }
}

fn quote_failure(
    api: &Api,
    chain: &str,
    admission: Admission<'_>,
    error: xone_domain::Error,
) -> HttpError {
    if exact_out::missing_state(&error) {
        return HttpError::new(
            StatusCode::NOT_FOUND,
            json!({"error":"NO_ROUTE", "reason":error.0}),
        );
    }
    if !matches!(error.0.as_str(), "CHAIN_NOT_READY" | "STATE_TOO_OLD") {
        return failure(error);
    }
    // Report the published head at response time, even if revoked. The replay
    // cursor can already point to a staged reorg barrier, which is not a head.
    let watermark = match api.replica.diagnostic_view(chain) {
        Ok(view) => {
            // Diagnostics can observe a different publication from the one
            // used for quoting, or one that never reached quote admission.
            if !admission.allows_source(&view.source) {
                return failure(err("TENANT_POLICY_DENIED"));
            }
            let r = &view.reference;
            json!({
                "numberOrSlot": r.block.number_or_slot.to_string(),
                "blockHash": r.block.hash,
                "timestampMs": r.block.timestamp_ms.to_string(),
                "journalSeq": r.journal_seq.to_string(),
                "canonicalEpoch": r.canonical_epoch.to_string(),
                "onlineGeneration": r.online_generation.to_string(),
            })
        }
        Err(e) if e.0 == "CHAIN_NOT_READY" => Value::Null,
        Err(e) => return failure(e),
    };
    let mut response = failure(error);
    response.body["chainKey"] = json!(chain);
    response.body["stateWatermark"] = watermark;
    response
}

async fn respond_exact_in(
    api: &Api,
    request: QuoteRequest,
    admission: Admission<'_>,
) -> std::result::Result<Json<Value>, HttpError> {
    let chain = request.chain_key.clone();
    api.quote_for(request, admission).await
        .map(Json)
        .map_err(|e| quote_failure(api, &chain, admission, e))
}
fn exact_in_settlement_hash(plan_hash: &str, settlements: &Value) -> Result<String> {
    hash(&("exact-in-route-settlement/v1", plan_hash, settlements))
}

fn exact_in_settlements(
    allocation: &xone_optimizer::Allocation,
    traces: &[xone_routing::ExactInAmountTrace],
) -> Result<Option<Value>> {
    if traces.is_empty() {
        return Ok(None);
    }
    if traces.len() != allocation.routes.len() {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    let mut settlements = Vec::with_capacity(traces.len());
    for (index, (route, trace)) in allocation.routes.iter().zip(traces).enumerate() {
        if trace.amounts.len() != route.path.edges.len() + 1
            || trace.amounts.len() != route.path.tokens.len()
            || trace.amount_units.len() != trace.amounts.len()
            || trace.amounts.first() != Some(&route.amount_in)
            || trace.amounts.last() != Some(&route.amount_out)
        {
            return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
        }
        let mut settlement = json!({
            "routeIndex": index,
            "tokens": route.path.tokens,
            "amounts": trace.amounts,
            "amountUnits": trace.amount_units,
        });
        if !trace.intermediate_transfer_fees.is_empty() {
            let mut transfers = Vec::with_capacity(trace.intermediate_transfer_fees.len());
            for (&hop, fee) in &trace.intermediate_transfer_fees {
                if !route.path.edges.get(hop).is_some_and(|edge| edge.orca_two_hop)
                    || hop == route.path.edges.len() - 1
                {
                    return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
                }
                let gross = &trace.amounts[hop + 1];
                if fee == &Amount::zero() || fee >= gross || trace.amount_units[hop + 1] != "token-atom" {
                    return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
                }
                transfers.push(json!({
                    "hopIndex": hop, "token": route.path.tokens[hop + 1],
                    "amountDebited": gross, "transferFee": fee,
                    "amountDelivered": Amount::checked(&gross.0 - &fee.0)?,
                }));
            }
            settlement["intermediateTransfers"] = json!(transfers);
        }
        settlements.push(settlement);
    }
    Ok(Some(json!(settlements)))
}

fn replay_exact_in_settlements(
    pools: &[Pool],
    allocation: &xone_optimizer::Allocation,
    funds: Option<xone_routing::Funds<'_>>,
    can_continue: impl Fn() -> bool,
) -> Result<Option<Value>> {
    if !can_continue() {
        return Ok(None);
    }
    let mut state = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let mut traces = Vec::with_capacity(allocation.routes.len());
    for route in &allocation.routes {
        if !can_continue() {
            return Ok(None);
        }
        let (trace, next) = xone_routing::evaluate_path_owned_with_trace(
            state, &route.path.edges, &route.amount_in, funds,
        )?;
        traces.push(trace);
        state = next;
    }
    exact_in_settlements(allocation, &traces)
}

fn shared_suffix_evidence(
    plan_hash: &str,
    candidate: xone_optimizer::shared_v2::SharedSuffixQuote,
) -> Result<Value> {
    let candidate_hash = hash(&(
        xone_optimizer::shared_v2::CANDIDATE_VERSION,
        plan_hash,
        &candidate,
    ))?;
    Ok(json!({
        "scope": "SNAPSHOT_SHARED_V2_SUFFIX_REPLAY",
        "basisPlanHash": plan_hash,
        "candidateHash": candidate_hash,
        "candidate": candidate,
    }))
}

fn shared_prefix_evidence(
    plan_hash: &str,
    candidate: xone_optimizer::shared_v2::SharedFlowQuote,
) -> Result<Value> {
    let candidate_hash = hash(&(
        xone_optimizer::shared_v2::PREFIX_CANDIDATE_VERSION,
        plan_hash,
        &candidate,
    ))?;
    Ok(json!({
        "scope": "SNAPSHOT_SHARED_V2_PREFIX_REPLAY",
        "basisPlanHash": plan_hash,
        "candidateHash": candidate_hash,
        "candidate": candidate,
        "executionSupported": false,
    }))
}

fn shared_dag_evidence(
    plan_hash: &str,
    candidate: xone_optimizer::shared_v2::SharedFlowQuote,
) -> Result<Value> {
    let candidate_hash = hash(&(
        xone_optimizer::shared_v2::dag::CANDIDATE_VERSION,
        plan_hash,
        &candidate,
    ))?;
    Ok(json!({
        "scope": "SNAPSHOT_SHARED_V2_DAG_REPLAY",
        "basisPlanHash": plan_hash,
        "candidateHash": candidate_hash,
        "candidate": candidate,
        "executionSupported": false,
    }))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildRequest {
    #[serde(default, rename = "checkV3LocalSimulation")]
    check_v3_local_simulation: bool,
    #[serde(
        default,
        rename = "checkV3Signed",
        deserialize_with = "evm_request::optional_object"
    )]
    check_v3_signed: Option<evm_request::V3SignedRequest>,
    #[serde(default, rename = "checkLfjFunding")]
    check_lfj_funding: bool,
    #[serde(default, rename = "checkLfjSimulation")]
    check_lfj_simulation: bool,
    #[serde(
        default,
        rename = "checkLfjLatest",
        deserialize_with = "evm_request::optional_object"
    )]
    check_lfj_latest: Option<xone_execution_preparation::evm_rpc::LfjFees>,
    #[serde(
        default,
        rename = "checkLfjPreflight",
        deserialize_with = "evm_request::optional_object"
    )]
    check_lfj_preflight: Option<xone_execution_preparation::evm_rpc::LfjFees>,
    #[serde(
        default,
        rename = "checkLfjSigned",
        deserialize_with = "evm_request::optional_object"
    )]
    check_lfj_signed: Option<evm_request::SignedRequest>,
    #[serde(default, rename = "checkBaseFunding")]
    check_base_funding: bool,
    #[serde(default, rename = "checkBaseSimulation")]
    check_base_simulation: bool,
    #[serde(
        default,
        rename = "checkBaseFees",
        deserialize_with = "evm_request::optional_object"
    )]
    check_base_fees: Option<xone_execution_preparation::evm_rpc::BaseSplitFees>,
    #[serde(
        default,
        rename = "checkBaseSigned",
        deserialize_with = "evm_request::optional_object"
    )]
    check_base_signed: Option<evm_request::SignedRequest>,
    #[serde(default, rename = "checkEvmSimulation")]
    check_evm_simulation: bool,
    #[serde(default, rename = "sharedSuffixCandidateHash")]
    shared_suffix_candidate_hash: Option<String>,
    #[serde(default, rename = "sharedPrefixCandidateHash")]
    shared_prefix_candidate_hash: Option<String>,
    #[serde(default, rename = "sharedDagCandidateHash")]
    shared_dag_candidate_hash: Option<String>,
    #[serde(default, rename = "executionSelectionHash")]
    execution_selection_hash: Option<String>,
}

async fn build_transaction(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    // A build can trigger a full local and independent simulation.
    let admission = api.admit(&headers, Bucket::Simulation)?;
    let mut request: BuildRequest =
        read_execution_request(&api, request, deadline, "INVALID_BUILD_REQUEST").await?;
    if (request.check_base_signed.is_some() || request.check_lfj_signed.is_some()
        || request.check_v3_signed.is_some())
        && !admission.is_admin()
    {
        return Err(failure(err("TENANT_POLICY_DENIED")));
    }
    if request.check_v3_signed.is_some() && !request.check_v3_local_simulation {
        return Err(failure(err("INVALID_BUILD_REQUEST")));
    }
    admission.check_cached(&api, &id)?;
    if !valid_shared_candidate_request([
        request.shared_prefix_candidate_hash.as_deref(),
        request.shared_suffix_candidate_hash.as_deref(),
        request.shared_dag_candidate_hash.as_deref(),
        request.execution_selection_hash.as_deref(),
    ]) {
        return Err(failure(err("INVALID_BUILD_REQUEST")));
    }
    let explicit_candidate = request.shared_prefix_candidate_hash.is_some()
        || request.shared_suffix_candidate_hash.is_some()
        || request.shared_dag_candidate_hash.is_some();
    use base_v3_execution::Mode;
    let base_mode = match (
        request.check_base_funding,
        request.check_base_simulation,
        request.check_base_fees.as_ref(),
        request.check_base_signed.as_ref(),
    ) {
        (false, false, None, None) => None,
        (true, false, None, None) => Some(Mode::Funding),
        (false, true, None, None) => Some(Mode::Simulation(None)),
        (false, false, Some(fees), None) => Some(Mode::Simulation(Some(fees))),
        (false, false, None, Some(signed)) => Some(Mode::Signed(signed)),
        _ => return Err(failure(err("INVALID_BUILD_REQUEST"))),
    };
    use lfj_execution::Mode as LfjMode;
    let lfj_mode = match (
        request.check_lfj_funding,
        request.check_lfj_simulation,
        request.check_lfj_latest.as_ref(),
        request.check_lfj_signed.as_ref(),
        request.check_lfj_preflight.as_ref(),
    ) {
        (false, false, None, None, None) => None,
        (true, false, None, None, None) => Some(LfjMode::Funding),
        (false, true, None, None, None) => Some(LfjMode::Simulation),
        (false, false, Some(fees), None, None) => Some(LfjMode::Latest(fees)),
        (false, false, None, Some(signed), None) => Some(LfjMode::Signed(signed)),
        (false, false, None, None, Some(fees)) => Some(LfjMode::Preflight(fees)),
        _ => return Err(failure(err("INVALID_BUILD_REQUEST"))),
    };
    let local_v3 = if request.check_v3_local_simulation {
        if base_mode.is_some()
            || lfj_mode.is_some()
            || explicit_candidate
            || request.execution_selection_hash.is_some()
            || request.check_evm_simulation
        {
            return Err(failure(err("INVALID_BUILD_REQUEST")));
        }
        let cached = load_simulation_quote(&api, &id)?;
        let backend = api.evm_simulation_for(&cached.context().chain_key)
            .ok_or_else(|| failure(err("EXECUTION_ADAPTER_UNSUPPORTED")))?;
        Some(backend.local_v3_binding(&api.config, &cached).map_err(failure)?)
    } else {
        None
    };
    if let Some(mode) = lfj_mode {
        if base_mode.is_some()
            || explicit_candidate
            || request.execution_selection_hash.is_some()
            || request.check_evm_simulation
        {
            return Err(failure(err("INVALID_BUILD_REQUEST")));
        }
        return lfj_execution::build(&api, &id, deadline, mode)
            .await?
            .map(Json)
            .ok_or_else(|| failure(err("EXECUTION_ADAPTER_UNSUPPORTED")));
    }
    if let Some(mode) = base_mode {
        if explicit_candidate
            || request.execution_selection_hash.is_some()
            || request.check_evm_simulation
        {
            return Err(failure(err("INVALID_BUILD_REQUEST")));
        }
        return base_v3_execution::build(&api, &id, deadline, mode)
            .await?
            .map(Json)
            .ok_or_else(|| failure(err("EXECUTION_ADAPTER_UNSUPPORTED")));
    }
    let mut verified_router = false;
    if api.has_evm_simulation() && !explicit_candidate && local_v3.is_none() {
        let cached = load_simulation_quote(&api, &id)?;
        if let Some(backend) = api.evm_simulation_for(&cached.context().chain_key) {
            let effective = cached.response()["executionSelectionHash"].as_str();
            if request.execution_selection_hash.is_none() {
                request.execution_selection_hash = effective.map(str::to_owned);
            }
            verified_router = backend.fixture().execution_environment.atomic_v2_simulator_version().is_some()
                && (effective.is_some() || !backend.uses_singleton_cancun() || cached.uses_uniswap_v3()
                    || cached.response()["verification"]["simulatorVersion"] == xone_simulation::evm_fixture::MIXED_V2_V3_SIMULATOR_VERSION)
                && request.execution_selection_hash.as_deref() == effective
                && quote_verification::is_verified_router_execution(cached.response());
        }
    }
    let shared = explicit_candidate || request.execution_selection_hash.is_some();
    // Historical OP calls need the exact signed bytes to measure data fees.
    // Prepare a reserve first, without claiming a successful unsigned replay.
    let op_template = if (explicit_candidate || local_v3.is_some()) && !request.check_evm_simulation
    {
        let selected = load_simulation_quote(&api, &id)?;
        api.evm_simulation_for(&selected.context().chain_key)
            .filter(|backend| backend.has_op_source())
            .map(|backend| (backend.clone(), selected))
    } else {
        None
    };
    if request.check_evm_simulation && !shared && !verified_router {
        let cached = load_simulation_quote(&api, &id)?;
        if !cached.is_trident() || cached.context().chain_key != "evm:137" {
            return Err(failure(err("INVALID_BUILD_REQUEST")));
        }
        return trident_execution::build_checked(&api, &id, deadline).await;
    }
    if (shared || verified_router || local_v3.is_some()) && op_template.is_none() {
        let Json(evidence) = run_simulation(
            &api,
            &id,
            deadline,
            SimulationRequest {
                check_evm_simulation: request.check_evm_simulation || verified_router,
                verified_router_build: verified_router,
                shared_suffix_candidate_hash: request.shared_suffix_candidate_hash,
                shared_prefix_candidate_hash: request.shared_prefix_candidate_hash,
                shared_dag_candidate_hash: request.shared_dag_candidate_hash,
                execution_selection_hash: request.execution_selection_hash,
                ..Default::default()
            },
        )
        .await?;
        if evidence["verification"]["success"] != true
            || evidence["costs"]["callerApproval"]["status"] != "SUFFICIENT"
        {
            return Err(failure(err("SIMULATION_FAILED")));
        }
        let mut response = json!({
            "quoteId": evidence["quoteId"], "quoteViewId": evidence["quoteViewId"],
            "planHash": evidence["planHash"], "snapshotRef": evidence["snapshotRef"],
            "bindingHash": evidence["bindingHash"], "bundleHash": evidence["bundleHash"],
            "simulationEvidenceHash": xone_domain::hash(&evidence).map_err(failure)?,
            "transaction": evidence["transaction"],
            "transactionContext": evidence["transactionContext"], "costs": evidence["costs"],
            "authority": evidence["authority"], "verified": false, "ready": false,
            "blockers": ["LIVE_STATE_AND_COMPLETE_CHAIN_FEE_VALIDATION_REQUIRED"],
            "requiresSignature": true, "signed": false, "submitted": false,
        });
        for field in [
            "sharedDagCandidateHash",
            "sharedPrefixCandidateHash",
            "sharedSuffixCandidateHash",
            "sharedBasisPlanHash",
            "executionSelectionHash",
            "nodeSimulation",
            "quoteVerificationEvidenceId",
            "routeLimits",
        ] {
            if let Some(value) = evidence.get(field) {
                response[field] = value.clone();
            }
        }
        if verified_router {
            response["independentExecutionVerified"] = true.into();
        }
        let current = load_simulation_quote(&api, &id)?;
        if let Some(bound) = &local_v3 {
            admission.check_cached(&api, &id)?;
            candidate_costs::recheck_ordered_fee(current.response(), &evidence, current.context())
                .map_err(failure)?;
            router_build::attach_local_v3(&mut response, &evidence, current.response(), bound)
                .map_err(failure)?;
            if matches!(
                bound.transaction.chain_key.as_str(),
                "evm:137" | "evm:43114"
            ) {
                let fixture = api
                    .evm_simulation_for(&bound.transaction.chain_key)
                    .ok_or_else(|| failure(err("EXECUTION_ADAPTER_UNSUPPORTED")))?
                    .fixture();
                response["sourceAnchor"] = json!(fixture.state_anchor);
                response["executionEnvironment"] = json!(fixture.execution_environment);
            }
        }
        router_build::finish(&current, &mut response, Some(&evidence), explicit_candidate)
            .map_err(failure)?;
        if let Some(signed) = request.check_v3_signed {
            let bound = local_v3.as_ref().ok_or_else(|| failure(err("INVALID_BUILD_REQUEST")))?;
            let verified = signed.verify(&bound.transaction, &response).map_err(failure)?;
            if Instant::now() >= deadline {
                return Err(failure(err("BUDGET_EXHAUSTED")));
            }
            router_build::check_fresh(&current).map_err(failure)?;
            return Ok(Json(verified));
        }
        return Ok(Json(response));
    }
    if op_template.is_none() {
        if let Some(response) = v4_execution::build(&api, &id, deadline)
            .await
            .map_err(failure)?
        {
            return Ok(Json(response));
        }
        if let Some(response) = curve_ng_execution::build(&api, &id, deadline)
            .await
            .map_err(failure)?
        {
            return Ok(Json(response));
        }
        if let Some(response) = trident_execution::build(&api, &id, deadline, None)
            .await
            .map_err(failure)?
        {
            return Ok(Json(response));
        }
    }
    let op_build = if op_template.is_some() {
        op_template
    } else if api.has_evm_simulation() {
        let selected = load_simulation_quote(&api, &id)?;
        api.evm_simulation_for(&selected.context().chain_key)
            .filter(|backend| backend.has_op_source())
            .map(|backend| (backend.clone(), selected))
    } else {
        None
    };
    if let Some((backend, selected)) = op_build {
        let candidate = local_simulation::SharedCandidate::from_hashes(
            request.shared_suffix_candidate_hash,
            request.shared_prefix_candidate_hash,
            request.shared_dag_candidate_hash,
        );
        let candidate_fields = candidate.as_ref().map(|candidate| -> std::result::Result<_, HttpError> {
            let digest = candidate.hash();
            let kind = candidate.quality_field();
            let row = shared_candidates::find_evidence(&selected.response()["quality"], kind, digest)
                .ok_or_else(|| failure(err("EXECUTION_SHARED_CANDIDATE_HASH")))?;
            Ok((candidate.response_field(), digest.to_owned(), kind, row["basisPlanHash"].clone()))
        }).transpose()?;
        if selected.expires() <= now_ms() {
            return Err(failure(err("QUOTE_EXPIRED")));
        }
        api.check_view(selected.view()).map_err(failure)?;
        api.check_quote_prices(selected.response())
            .map_err(failure)?;
        api.check_cached_state_policy(selected.view(), selected.response(), deadline)
            .await
            .map_err(failure)?;
        let mut response = backend
            .build_op_template(api.config.clone(), selected.clone(), deadline, candidate)
            .await
            .map_err(simulation_failure)?;
        api.check_cached_state_policy(selected.view(), selected.response(), deadline)
            .await
            .map_err(failure)?;
        if selected.expires() <= now_ms() {
            return Err(failure(err("QUOTE_EXPIRED")));
        }
        api.check_view(selected.view()).map_err(failure)?;
        api.check_quote_prices(selected.response())
            .map_err(failure)?;
        response["quoteId"] = id.clone().into();
        response["quoteViewId"] = selected.view().view_id.clone().into();
        let current = load_simulation_quote(&api, &id)?;
        if current.expires() <= now_ms() {
            return Err(failure(err("QUOTE_EXPIRED")));
        }
        api.check_view(current.view()).map_err(failure)?;
        if current.plan_hash() != selected.plan_hash() {
            return Err(failure(err("SNAPSHOT_REORGED")));
        }
        response["planHash"] = selected.plan_hash().into();
        if let Some((field, candidate_hash, kind, basis)) = candidate_fields {
            if shared_candidates::find_evidence(&current.response()["quality"], kind, &candidate_hash)
                .is_none_or(|row| row["basisPlanHash"] != basis)
            {
                return Err(failure(err("EXECUTION_SHARED_CANDIDATE_HASH")));
            }
            response[field] = candidate_hash.into();
            response["sharedBasisPlanHash"] = basis;
        }
        if let Some(bound) = &local_v3 {
            admission.check_cached(&api, &id)?;
            router_build::attach_op_v3(&mut response, current.response(), bound)
                .map_err(failure)?;
        }
        router_build::finish(&current, &mut response, None, explicit_candidate)
            .map_err(failure)?;
        if let Some(signed) = request.check_v3_signed {
            let bound = local_v3
                .as_ref()
                .ok_or_else(|| failure(err("INVALID_BUILD_REQUEST")))?;
            let mut verified = signed
                .verify(&bound.transaction, &response)
                .map_err(failure)?;
            let Json(replay) = run_simulation(
                &api,
                &id,
                deadline,
                SimulationRequest {
                    signed_op_transaction: Some(signed.into_op()),
                    ..Default::default()
                },
            )
            .await?;
            admission.check_cached(&api, &id)?;
            verified["opFees"] = router_build::signed_op_v3_fees(
                &response,
                &replay,
                bound,
                &verified["transactionHash"],
            )
            .map_err(failure)?;
            if Instant::now() >= deadline {
                return Err(failure(err("BUDGET_EXHAUSTED")));
            }
            router_build::check_fresh(&current).map_err(failure)?;
            return Ok(Json(verified));
        }
        return Ok(Json(response));
    }
    if !shared && !verified_router && !request.check_evm_simulation {
        if let Some(response) = base_v3_execution::build(&api, &id, deadline, Mode::Template).await? {
            return Ok(Json(response));
        }
        if let Some(response) = lfj_execution::build(&api, &id, deadline, lfj_execution::Mode::Template).await? {
            return Ok(Json(response));
        }
    }
    if api.exact_out_execution(&id).map_err(failure)? {
        return Err(failure(err("EXECUTION_ADAPTER_UNSUPPORTED")));
    }
    let cached = {
        let cache = api.cache.lock().map_err(|_| failure(err("CACHE_LOCK")))?;
        cache
            .get(&id)
            .cloned()
            .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?
    };
    if cached.expires <= now_ms() {
        return Err(failure(err("QUOTE_EXPIRED")));
    }
    api.check_view(&cached.view).map_err(failure)?;
    api.check_quote_prices(&cached.response).map_err(failure)?;
    xone_simulation::verify(&cached.plan).map_err(failure)?;
    Err(failure(err("EXECUTION_ADAPTER_UNSUPPORTED")))
}
fn simulation_failure(error: local_simulation::Failure) -> HttpError {
    let status = if error.code == "SIMULATION_BUSY" {
        StatusCode::TOO_MANY_REQUESTS
    } else if matches!(
        error.code.as_str(),
        "NATIVE_VALUATION_QUOTE_PRICE_CHANGED" | "EVM_NODE_SIMULATION_REORGED"
    ) {
        StatusCode::CONFLICT
    } else if error.code == "NATIVE_VALUATION_DURABLE_UNAVAILABLE" {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    HttpError::new(
        status,
        json!({"error":error.code,"phase":error.phase,"usage":error.usage}),
    )
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct SimulationRequest {
    #[serde(skip)]
    verified_router_build: bool,
    #[serde(default, rename = "checkTridentSourceState")]
    check_trident_source_state: bool,
    #[serde(default, rename = "checkTridentExecutionContext")]
    check_trident_execution_context: bool,
    #[serde(default, rename = "signedOpTransaction")]
    signed_op_transaction: Option<local_simulation::SignedOpRequest>,
    #[serde(default, rename = "signedEvmTransaction")]
    signed_evm_transaction: Option<xone_simulation::worker::SignedEvmTransaction>,
    #[serde(default, rename = "checkEvmReceipt")]
    check_evm_receipt: bool,
    #[serde(default, rename = "checkEvmSimulation")]
    check_evm_simulation: bool,
    #[serde(default, rename = "sharedSuffixCandidateHash")]
    shared_suffix_candidate_hash: Option<String>,
    #[serde(default, rename = "sharedPrefixCandidateHash")]
    shared_prefix_candidate_hash: Option<String>,
    #[serde(default, rename = "sharedDagCandidateHash")]
    shared_dag_candidate_hash: Option<String>,
    #[serde(default, rename = "executionSelectionHash")]
    execution_selection_hash: Option<String>,
}

fn valid_shared_candidate_request(fields: [Option<&str>; 4]) -> bool {
    let mut candidates = fields.into_iter().flatten();
    candidates.next().is_none_or(valid_candidate_hash) && candidates.next().is_none()
}

fn valid_candidate_hash(candidate: &str) -> bool {
    candidate.len() == 64
        && candidate
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

async fn read_execution_request<T: Default + serde::de::DeserializeOwned>(
    api: &Api,
    request: axum::extract::Request,
    deadline: Instant,
    invalid: &str,
) -> std::result::Result<T, HttpError> {
    let body = tokio::time::timeout_at(
        deadline.into(),
        axum::body::to_bytes(request.into_body(), api.config.config.api.max_body_bytes),
    )
    .await
    .map_err(|_| {
        simulation_failure(local_simulation::Failure::new(
            "SIMULATION_TIMEOUT",
            "request",
        ))
    })?
    .map_err(|_| failure(err(invalid)))?;
    if body.is_empty() {
        return Ok(T::default());
    }
    if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(failure(err(invalid)));
    }
    serde_json::from_slice(&body).map_err(|_| failure(err(invalid)))
}

async fn simulate_transaction(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: axum::extract::Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let started = Instant::now();
    let admission = api.admit(&headers, Bucket::Simulation)?;
    let deadline =
        started + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    let simulation_request: SimulationRequest =
        read_execution_request(&api, request, deadline, "INVALID_SIMULATION_REQUEST").await?;
    if !admission.is_admin() && (simulation_request.signed_evm_transaction.is_some()
        || simulation_request.signed_op_transaction.is_some()
        || simulation_request.check_evm_receipt)
    {
        return Err(failure(err("TENANT_POLICY_DENIED")));
    }
    admission.check_cached(&api, &id)?;
    if simulation_request.signed_evm_transaction.is_none() && simulation_request.check_evm_receipt
        || simulation_request.signed_evm_transaction.is_some()
            && simulation_request.signed_op_transaction.is_some()
        || simulation_request.check_evm_simulation
            && (simulation_request.check_evm_receipt
                || simulation_request.signed_evm_transaction.is_some()
                || simulation_request.signed_op_transaction.is_some())
        || !valid_shared_candidate_request([
            simulation_request.shared_prefix_candidate_hash.as_deref(),
            simulation_request.shared_suffix_candidate_hash.as_deref(),
            simulation_request.shared_dag_candidate_hash.as_deref(),
            simulation_request.execution_selection_hash.as_deref(),
        ])
        || (simulation_request.shared_prefix_candidate_hash.is_some()
            || simulation_request.shared_suffix_candidate_hash.is_some()
            || simulation_request.shared_dag_candidate_hash.is_some()
            || simulation_request.execution_selection_hash.is_some())
            && (simulation_request.check_evm_receipt
                || simulation_request.signed_evm_transaction.is_some())
        || simulation_request.execution_selection_hash.is_some()
            && simulation_request.signed_op_transaction.is_some()
    {
        return Err(failure(err("INVALID_SIMULATION_REQUEST")));
    }
    run_simulation(&api, &id, deadline, simulation_request).await
}

fn load_simulation_quote(
    api: &Api,
    id: &str,
) -> std::result::Result<local_simulation::Selection, HttpError> {
    let is_exact_out = api.exact_out_execution(id).map_err(failure)?;
    let cached = if is_exact_out {
        let cache = api
            .exact_out_cache
            .lock()
            .map_err(|_| failure(err("CACHE_LOCK")))?;
        local_simulation::Selection::ExactOut(
            cache
                .get(id)
                .cloned()
                .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?,
        )
    } else {
        let cache = api.cache.lock().map_err(|_| failure(err("CACHE_LOCK")))?;
        local_simulation::Selection::ExactIn(
            cache
                .get(id)
                .cloned()
                .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?,
        )
    };
    execution_binding::verify(id, cached.view(), cached.context(), cached.plan_hash(), cached.response())
        .map_err(failure)?;
    Ok(cached)
}

async fn run_simulation(
    api: &Api,
    id: &str,
    deadline: Instant,
    simulation_request: SimulationRequest,
) -> std::result::Result<Json<Value>, HttpError> {
    if !api.has_evm_simulation() {
        api.exact_out_execution(id).map_err(failure)?;
        return Err(failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")));
    }
    let cached = load_simulation_quote(api, id)?;
    let backend = api.evm_simulation_for(&cached.context().chain_key).cloned()
        .ok_or_else(|| failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")))?;
    if backend
        .fixture()
        .execution_environment
        .restricted_v3_version()
        .is_some()
        && (simulation_request.check_evm_receipt
            || simulation_request.check_evm_simulation
            || simulation_request.verified_router_build)
    {
        return Err(failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")));
    }
    if (simulation_request.check_trident_execution_context
        && (!simulation_request.check_trident_source_state || cached.context().chain_key != "evm:137"))
        || (simulation_request.check_evm_simulation
            && cached.is_trident() && !simulation_request.check_trident_execution_context)
    {
        return Err(failure(err("INVALID_SIMULATION_REQUEST")));
    }
    if simulation_request.check_trident_source_state
        && (!cached.is_trident()
            || simulation_request.check_evm_receipt
            || simulation_request.signed_evm_transaction.is_some()
            || simulation_request.signed_op_transaction.is_some()
            || simulation_request.shared_prefix_candidate_hash.is_some()
            || simulation_request.shared_suffix_candidate_hash.is_some()
            || simulation_request.shared_dag_candidate_hash.is_some()
            || simulation_request.execution_selection_hash.is_some())
    {
        return Err(failure(err("INVALID_SIMULATION_REQUEST")));
    }
    if cached.expires() <= now_ms() {
        return Err(failure(err("QUOTE_EXPIRED")));
    }
    api.check_view(cached.view()).map_err(failure)?;
    api.check_cached_state_policy(cached.view(), cached.response(), deadline)
        .await
        .map_err(failure)?;
    let trident_source = if simulation_request.check_trident_source_state {
        let anchor = &backend.fixture().state_anchor;
        let quote_block = &cached.view().reference.block;
        if anchor.chain_key != quote_block.chain_key || anchor.block_hash != quote_block.hash {
            return Err(failure(err("SIMULATION_ANCHOR_MISMATCH")));
        }
        let _permit = api.permits.clone().try_acquire_owned()
            .map_err(|_| failure(err("RATE_LIMITED")))?;
        Some(tokio::time::timeout_at(deadline.into(), async {
            if simulation_request.check_trident_execution_context {
                evm_receipt::verify_trident_execution_context(api, backend.fixture()).await?;
            }
            evm_receipt::verify_trident_accounts(api, backend.fixture()).await
        })
            .await
            .map_err(|_| simulation_failure(local_simulation::Failure::new("SIMULATION_TIMEOUT", "trident_state")))?
            .map_err(failure)?)
    } else {
        None
    };
    api.metrics
        .simulation_started
        .fetch_add(1, Ordering::Relaxed);
    let receipt_backend = simulation_request
        .check_evm_receipt
        .then(|| backend.clone());
    let mut shared_candidate = local_simulation::SharedCandidate::from_hashes(
        simulation_request.shared_suffix_candidate_hash,
        simulation_request.shared_prefix_candidate_hash,
        simulation_request.shared_dag_candidate_hash,
    );
    let selection_hash = simulation_request.execution_selection_hash.or_else(|| {
        if shared_candidate.is_some()
            || simulation_request.signed_evm_transaction.is_some()
            || simulation_request.signed_op_transaction.is_some()
            || simulation_request.check_trident_source_state
        {
            return None;
        }
        cached.response()["executionSelectionHash"]
            .as_str()
            .map(str::to_owned)
    });
    let execution_selection =
        if let Some(selection_hash) = selection_hash {
            let choice = &cached.response()["quality"]["costRanking"]["executionSelection"];
            let bad = || failure(err("EXECUTION_SELECTION_HASH_MISMATCH"));
            if choice["selectionHash"].as_str() != Some(selection_hash.as_str()) {
                return Err(bad());
            }
            shared_candidate = Some(
                local_simulation::SharedCandidate::from_execution_selection(choice)
                    .map_err(failure)?,
            );
            Some((selection_hash, choice))
        } else {
            None
        };
    if shared_candidate.is_none() && cached.response()["quality"]["orderedExecutionAvailable"] == false {
        return Err(failure(err("EXECUTION_ADAPTER_UNSUPPORTED")));
    }
    let ordered_quote_replay = shared_candidate.is_none()
        && simulation_request.signed_evm_transaction.is_none()
        && simulation_request.signed_op_transaction.is_none()
        && !simulation_request.check_trident_source_state
        && cached.context().chain_key.starts_with("evm:")
        && cached.response()["verification"]["level"] == "VERIFIED";
    let verified_execution = simulation_request.verified_router_build
        || ordered_quote_replay
        || execution_selection.as_ref().is_some_and(|(selection_hash, _)| {
            cached.response()["executionSelectionHash"] == *selection_hash
                && quote_verification::is_verified_router_execution(cached.response())
        });
    if verified_execution {
        api.recheck_verified_quote(
            cached.quote_verification_evidence(),
            cached.view(),
            cached.expires(),
            deadline,
        )
        .await
        .map_err(failure)?;
    }
    let check_evm_simulation = simulation_request.check_evm_simulation || verified_execution;
    let backend = if check_evm_simulation
        && (shared_candidate.is_some() || verified_execution)
        && api.config.config.simulation.evm_fork_rpc_state(
            &cached.context().chain_key, &backend.fixture().execution_environment.fork,
        )
        && backend.fixture().state_anchor.chain_key == cached.context().chain_key
    {
        let fixture = evm_receipt::refresh_simulation_fixture(
            api,
            backend.fixture(),
            &cached.view().reference.block,
            [&cached.context().caller, &cached.context().recipient],
            deadline,
        )
        .await
        .map_err(simulation_failure)?;
        let caller = cached.context().caller.clone();
        let prepare =
            tokio::task::spawn_blocking(move || backend.with_verified_fixture(fixture, &caller));
        tokio::time::timeout_at(deadline.into(), prepare)
            .await
            .map_err(|_| {
                simulation_failure(local_simulation::Failure::new(
                    "SIMULATION_TIMEOUT",
                    "rpc_state",
                ))
            })?
            .map_err(|_| failure(err("SIMULATION_FAILED")))?
            .map_err(failure)?
    } else {
        backend
    };
    if verified_execution
        && cached.response()["verification"]["executionContextBlockHash"]
            != backend.fixture().execution_environment.block_hash
    {
        return Err(simulation_failure(local_simulation::Failure::new(
            "EVM_NODE_SIMULATION_REORGED",
            "verification",
        )));
    }
    if let Some((_, choice)) = &execution_selection {
        let block = choice["executionBlockHash"]
            .as_str()
            .ok_or_else(|| failure(err("EXECUTION_SELECTION_HASH_MISMATCH")))?;
        if block != backend.fixture().execution_environment.block_hash {
            return Err(simulation_failure(local_simulation::Failure::new(
                "EVM_NODE_SIMULATION_REORGED",
                "execution_selection",
            )));
        }
    }
    let native_backend = check_evm_simulation.then(|| backend.clone());
    let trident_context_backend = simulation_request
        .check_trident_execution_context
        .then(|| backend.clone());
    let executed = if let Some(candidate) = shared_candidate {
        let field = candidate.response_field();
        let digest = candidate.hash().to_owned();
        let basis = shared_candidates::find_evidence(
            &cached.response()["quality"], candidate.quality_field(), &digest,
        ).map_or(Value::Null, |row| row["basisPlanHash"].clone());
        backend
            .execute_shared(
                api.config.clone(), cached.clone(), deadline, candidate,
                simulation_request.signed_op_transaction,
            )
            .await
            .and_then(|mut response| {
                response[field] = digest.into();
                response["sharedBasisPlanHash"] = basis.clone();
                if let Some((selection_hash, choice)) = execution_selection {
                    if choice["sharedBasisPlanHash"] != basis {
                        return Err(local_simulation::Failure::new(
                            "EXECUTION_SELECTION_HASH_MISMATCH", "execution_selection",
                        ));
                    }
                    candidate_costs::recheck_execution_selection(
                        choice,
                        &response,
                        cached.context(),
                        matches!(&cached, local_simulation::Selection::ExactOut(_)),
                    )
                    .map_err(|error| {
                        local_simulation::Failure::new(&error.0, "execution_selection")
                    })?;
                    response["executionSelectionHash"] = selection_hash.into();
                }
                Ok(response)
            })
    } else if let Some(signed) = simulation_request.signed_evm_transaction {
        backend
            .execute_signed_evm(api.config.clone(), cached.clone(), deadline, signed)
            .await
    } else if let Some(signed) = simulation_request.signed_op_transaction {
        backend
            .execute_signed_op(api.config.clone(), cached.clone(), deadline, signed)
            .await
    } else {
        backend
            .execute(api.config.clone(), cached.clone(), deadline)
            .await
    };
    let executed = match (executed, receipt_backend) {
        (Ok(mut response), Some(backend)) => evm_receipt::compare(
            api,
            backend.fixture(),
            cached.context(),
            &response,
            deadline,
        )
        .await
        .map(|observed| {
            response["nodeReceipt"] = observed;
            response
        }),
        (executed, _) => executed,
    };
    let executed = match (executed, native_backend) {
        (Ok(mut response), Some(backend)) => evm_receipt::compare_simulation(
            api,
            backend.fixture(),
            cached.context(),
            &response,
            trident_source.as_ref(),
            deadline,
        )
        .await
        .map(|observed| {
            response["nodeSimulation"] = observed;
            response
        }),
        (executed, _) => executed,
    };
    let mut response = match executed {
        Ok(response) => response,
        Err(error) => {
            if error.code == "SIMULATION_BUSY" {
                api.metrics.simulation_busy.fetch_add(1, Ordering::Relaxed);
            } else {
                api.metrics
                    .simulation_failed
                    .fetch_add(1, Ordering::Relaxed);
            }
            return Err(simulation_failure(error));
        }
    };
    if let Some(observation) = trident_source {
        response["sourceAccountProofs"] = observation;
    }
    if let Some(backend) = trident_context_backend {
        let _permit = api
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure(err("RATE_LIMITED")))?;
        let context = evm_receipt::verify_trident_execution_context(api, backend.fixture());
        response["tridentExecutionContext"] = tokio::time::timeout_at(deadline.into(), context)
            .await
            .map_err(|_| {
                simulation_failure(local_simulation::Failure::new(
                    "SIMULATION_TIMEOUT",
                    "trident_environment",
                ))
            })?
            .map_err(failure)?;
    }
    api.check_cached_state_policy(cached.view(), cached.response(), deadline)
        .await
        .map_err(failure)?;
    if verified_execution {
        let verification = &cached.response()["verification"];
        let stored = cached
            .quote_verification_evidence()
            .ok_or_else(|| failure(err("SIMULATION_FAILED")))?;
        quote_verification::recheck_execution_evidence(
            cached.response(), stored, &response, cached.context(),
        ).map_err(failure)?;
        api.recheck_verified_quote(Some(stored), cached.view(), cached.expires(), deadline)
            .await
            .map_err(failure)?;
        response["quoteVerificationEvidenceId"] = verification["evidenceId"].clone();
    }
    match cached {
        local_simulation::Selection::ExactIn(cached) => {
            publish_simulation(api, id, &cached, response)
        }
        local_simulation::Selection::ExactOut(cached) => {
            publish_exact_out_simulation(api, id, &cached, response)
        }
    }
}
fn record_simulation_evidence(
    response: &Value,
    quote: &Value,
    baseline: &mut Option<Value>,
    shared: &mut BTreeMap<String, Value>,
    shared_op: &mut BTreeMap<String, Value>,
) -> std::result::Result<(), HttpError> {
    for (field, candidate_kind, mismatch) in [
        (
            "sharedDagCandidateHash",
            "sharedDag",
            "EXECUTION_SHARED_DAG_HASH_MISMATCH",
        ),
        (
            "sharedPrefixCandidateHash",
            "sharedPrefix",
            "EXECUTION_SHARED_PREFIX_HASH_MISMATCH",
        ),
        (
            "sharedSuffixCandidateHash",
            "sharedSuffix",
            "EXECUTION_SHARED_SUFFIX_HASH_MISMATCH",
        ),
    ] {
        if let Some(candidate) = response.get(field) {
            let hash = candidate.as_str().ok_or_else(|| failure(err(mismatch)))?;
            if shared_candidates::find_evidence(&quote["quality"], candidate_kind, hash)
                .is_none_or(|row| row["basisPlanHash"] != response["sharedBasisPlanHash"])
            {
                return Err(failure(err(mismatch)));
            }
            if let Some(node) = response.get("nodeSimulation") {
                shared.insert(
                    hash.to_owned(),
                    json!({
                        "kind": candidate_kind,
                        "simulationEvidenceHash": xone_domain::hash(response).map_err(failure)?,
                        "transactionCommitment": xone_domain::hash(&response["transaction"]).map_err(failure)?,
                        "nodeSimulation": node,
                    }),
                );
            }
            if response["verification"]["level"] == "LOCAL_SIGNED_HISTORICAL_OP_EXECUTED"
                && response["verification"]["success"] == true
            {
                shared_op.insert(hash.to_owned(), response.clone());
            }
            return Ok(());
        }
    }
    *baseline = Some(response.clone());
    Ok(())
}

fn publish_simulation(
    api: &Api,
    id: &str,
    cached: &Cached,
    mut response: Value,
) -> std::result::Result<Json<Value>, HttpError> {
    if cached.expires <= now_ms() {
        return Err(failure(err("QUOTE_EXPIRED")));
    }
    api.check_view(&cached.view).map_err(failure)?;
    api.check_quote_prices(&cached.response).map_err(failure)?;
    response["quoteId"] = id.into();
    response["quoteViewId"] = cached.view.view_id.clone().into();
    response["planHash"] = cached.plan.plan_hash.clone().into();
    response["snapshotRef"] =
        serde_json::to_value(&cached.plan.snapshot).map_err(|_| failure(err("HASH_ENCODING")))?;
    response["verification"]["verified"] = false.into();
    {
        let mut cache = api.cache.lock().map_err(|_| failure(err("CACHE_LOCK")))?;
        let current = cache
            .get_mut(id)
            .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?;
        if current.expires <= now_ms() {
            return Err(failure(err("QUOTE_EXPIRED")));
        }
        api.check_view(&current.view).map_err(failure)?;
        if current.plan.plan_hash != cached.plan.plan_hash {
            return Err(failure(err("SNAPSHOT_REORGED")));
        }
        if let Some(expected) = response.get("apiPreparationHash") {
            if current.evm_preparation.as_ref().is_none_or(|p| {
                Some(p.hash.as_str()) != expected.as_str()
                    || cached.evm_preparation.as_ref().is_none_or(|old| !p.same_entry(old))
            }) {
                return Err(failure(err("EVM_PREPARATION_REPLACED")));
            }
        }
        record_simulation_evidence(
            &response,
            &current.response,
            &mut current.simulation_evidence,
            &mut current.shared_node_evidence,
            &mut current.shared_op_evidence,
        )?;
        if let Some(prepared) = &mut current.evm_preparation {
            prepared.record_review(&response);
        }
    }
    if response["verification"]["success"] == true {
        api.metrics
            .simulation_success
            .fetch_add(1, Ordering::Relaxed);
    } else {
        api.metrics
            .simulation_failed
            .fetch_add(1, Ordering::Relaxed);
    }
    Ok(Json(response))
}
fn publish_exact_out_simulation(
    api: &Api,
    id: &str,
    cached: &exact_out::ExactOutCached,
    mut response: Value,
) -> std::result::Result<Json<Value>, HttpError> {
    if cached.expires <= now_ms() {
        return Err(failure(err("QUOTE_EXPIRED")));
    }
    api.check_view(&cached.view).map_err(failure)?;
    api.check_quote_prices(&cached.response).map_err(failure)?;
    response["quoteId"] = id.into();
    response["quoteViewId"] = cached.view.view_id.clone().into();
    response["planHash"] = cached.plan.plan_hash.clone().into();
    response["snapshotRef"] =
        serde_json::to_value(&cached.plan.snapshot).map_err(|_| failure(err("HASH_ENCODING")))?;
    response["verification"]["verified"] = false.into();
    {
        let mut cache = api
            .exact_out_cache
            .lock()
            .map_err(|_| failure(err("CACHE_LOCK")))?;
        let current = cache
            .get_mut(id)
            .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?;
        if current.expires <= now_ms() {
            return Err(failure(err("QUOTE_EXPIRED")));
        }
        api.check_view(&current.view).map_err(failure)?;
        if current.plan.plan_hash != cached.plan.plan_hash {
            return Err(failure(err("SNAPSHOT_REORGED")));
        }
        if let Some(expected) = response.get("apiPreparationHash") {
            if current.evm_preparation.as_ref().is_none_or(|p| {
                Some(p.hash.as_str()) != expected.as_str()
                    || cached.evm_preparation.as_ref().is_none_or(|old| !p.same_entry(old))
            }) {
                return Err(failure(err("EVM_PREPARATION_REPLACED")));
            }
        }
        record_simulation_evidence(
            &response,
            &current.response,
            &mut current.simulation_evidence,
            &mut current.shared_node_evidence,
            &mut current.shared_op_evidence,
        )?;
        if let Some(prepared) = &mut current.evm_preparation {
            prepared.record_review(&response);
        }
    }
    if response["verification"]["success"] == true {
        api.metrics
            .simulation_success
            .fetch_add(1, Ordering::Relaxed);
    } else {
        api.metrics
            .simulation_failed
            .fetch_add(1, Ordering::Relaxed);
    }
    Ok(Json(response))
}

async fn evidence(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit(&headers, Bucket::Internal)?;
    {
        let cache = api.cache.lock().map_err(|_| failure(err("CACHE_LOCK")))?;
        if let Some(cached) = cache.get(&id) {
            return Ok(Json(
                json!({"quote":&*cached.response,"execution_plan":cached.plan,"expired":cached.expires<=now_ms(),"snapshot_valid":cached.view.is_valid(),"price_current":api.check_quote_prices(&cached.response).is_ok(),"simulation_evidence":cached.simulation_evidence,"quote_verification_evidence":cached.quote_verification_evidence,"shared_node_evidence":cached.shared_node_evidence}),
            ));
        }
    }
    api.exact_out_evidence(&id).map(Json).map_err(failure)
}

async fn quote_options(
    State(api): State<Api>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, HttpError> {
    let admission = api.admit_catalog(&headers)?;
    let mut chains = Vec::new();
    for configured in &api.config.config.chains {
        if !admission.allows_chain(&configured.key) {
            continue;
        }
        let (view, ready) = api.diagnostic_chain(&configured.key);
        if !admission.is_admin() && view.as_ref().is_none_or(|v| !admission.allows_source(&v.source)) {
            continue;
        }
        let evm_backend = api.evm_simulation_for(&configured.key);
        let mut pools = Vec::new();
        let mut tokens = std::collections::BTreeSet::new();
        let solana_verified_bank = ready && admission.allows_verification("VERIFIED")
            && candidate_costs::solana_enabled(&api.config, &configured.key)
            && view.as_ref().is_some_and(|v| solana_simulation::has_versioned_bank(v))
            && api.solana_sbf.as_ref().is_some_and(|engine| engine.uses_rpc_capture());
        if let Some(ref v) = view {
            let mut by_pool = BTreeMap::<&str, Vec<(&String, &xone_routing::Edge)>>::new();
            if ready {
                for (from, edges) in &v.graph.adjacency {
                    for edge in edges.iter() {
                        by_pool.entry(&edge.pool_id).or_default().push((from, edge));
                    }
                }
            }
            for pool in v.pools.iter() {
                let mut directions = Vec::new();
                if let Some(edges) = by_pool.get(pool.pool_id.as_str()) {
                    for (from, edge) in edges {
                        let mut modes = vec!["EXACT_IN"];
                        if xone_protocol_math::exact_out::supports_pair(pool, from, &edge.to) {
                            modes.push("EXACT_OUT");
                        }
                        modes.retain(|mode| admission.allows_mode(mode));
                        if modes.is_empty() {
                            continue;
                        }
                        tokens.insert((*from).clone());
                        tokens.insert(edge.to.clone());
                        directions
                            .push(json!({"sellToken":from,"buyToken":edge.to,"quoteModes":modes}));
                    }
                }
                let quote_modes = directions
                    .iter()
                    .flat_map(|d| d["quoteModes"].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .collect::<std::collections::BTreeSet<_>>();
                let trident = pool.protocol == xone_domain::trident::PROFILE;
                let trident_executor = trident_execution::executor(&api.config.config.api, pool);
                let mut estimate_only_quote_modes = Vec::new();
                if trident && trident_executor.is_none() && quote_modes.contains("EXACT_IN") {
                    estimate_only_quote_modes.push("EXACT_IN");
                }
                if quote_modes.contains("EXACT_OUT")
                    && (xone_routing::exact_out::estimate_only_pool(pool)
                        || (trident && !trident_executor.is_some_and(|executor| executor.exact_out)))
                {
                    estimate_only_quote_modes.push("EXACT_OUT");
                }
                let available = !directions.is_empty();
                let reason = v
                    .graph
                    .excluded_pools
                    .get(&pool.pool_id)
                    .map(String::as_str)
                    .or(if !ready {
                        Some("CHAIN_NOT_READY")
                    } else if !available {
                        Some("NO_SEARCHABLE_EDGE")
                    } else {
                        None
                    });
                let protocol_view = v
                    .protocol_views
                    .get(&format!("{}@{}", pool.protocol, pool.adapter_version))
                    .ok_or_else(|| failure(err("PROTOCOL_VIEW_MISSING")))?;
                let capability = &protocol_view.capabilities;
                let local_sbf = available
                    && api
                        .solana_sbf
                        .as_ref()
                        .is_some_and(|engine| engine.available(pool, &configured.genesis_hash));
                let wallet_submission = capability.wallet_submission
                    && local_sbf
                    && api.config.config.api.transaction_submission_enabled
                    && api.receipts.is_some()
                    && api
                        .config
                        .config
                        .api
                        .transaction_submission_chains
                        .iter()
                        .any(|key| key == &configured.key);
                let evm_preparation = available
                    && pool.protocol == xone_domain::v2_swap::PROFILE
                    && configured.rpc_urls.len() == 1
                    && api
                        .config
                        .config
                        .api
                        .evm_preparation
                        .get(&configured.key)
                        .is_some_and(|p| {
                            p.token_code_sha256.contains_key(&pool.token0)
                                && p.token_code_sha256.contains_key(&pool.token1)
                                && pool.v2.as_ref().is_some_and(|v| v.factory == p.factory)
                        });
                let router_local = evm_preparation
                    && evm_backend.is_some_and(|backend| {
                        !backend.uses_pancake_router()
                            && backend.matches_snapshot(&v.reference, &configured.genesis_hash)
                    });
                let pancake = api.config.config.api.pancake_v3_preparation.as_ref().filter(|cfg| {
                    admission.is_admin() && available
                        && configured.key == xone_execution_plan::pancake_v3::CHAIN
                        && xone_execution_plan::pancake_v3::supports_pool(pool, &cfg.token_code_sha256)
                });
                let prepared_code = pancake.is_some()
                    && (api.pancake_rpc.is_some()
                        || evm_backend.is_some_and(|backend| backend.requires_pancake_prepared_code()));
                let pancake_template = prepared_code || pancake.is_some_and(|cfg| {
                    evm_backend.is_some_and(|backend| {
                        backend.covers_pancake_pool(pool, &cfg.token_code_sha256)
                    })
                });
                let discovery_required = prepared_code || pancake_template && evm_backend.is_some_and(|backend| {
                    backend.requires_pancake_discovery(pool)
                });
                let pancake_local = pancake_template && !discovery_required && evm_backend.is_some_and(|backend| {
                    backend.matches_snapshot(&v.reference, &configured.genesis_hash)
                });
                let discovery_possible = pancake_template && pancake.is_some_and(|cfg| {
                    // A code-free template needs five contracts, two wallets and the fee recipient.
                    if prepared_code {
                        cfg.max_calls >= 8 + 14
                    } else {
                        evm_backend.is_some_and(|b| b.fixture().accounts.len().saturating_add(14) <= cfg.max_calls)
                    }
                });
                let pancake_refresh = if api.pancake_rpc.is_some() && pancake.is_some() {
                    discovery_possible
                } else {
                    pancake_template && evm_backend.is_some_and(|backend| {
                        let template = backend.fixture();
                        template.state_anchor.genesis_hash == xone_execution_plan::pancake_v3::GENESIS
                            && template.execution_environment.chain_id == 56
                            && template.execution_environment.fork == "shanghai"
                            && (!discovery_required || discovery_possible)
                            && pancake.is_some_and(|cfg| template.accounts.len().saturating_add(6) <= cfg.max_calls)
                    })
                };
                let evm_local = router_local || pancake_local;
                let evm_preparation = admission.is_admin() && (evm_preparation || pancake.is_some());
                let matching_backend = evm_backend.filter(|backend| {
                    available && backend.matches_snapshot(&v.reference, &configured.genesis_hash)
                });
                let v3_executor = matching_backend.and_then(|backend| backend.v3_executor_for_pool(pool));
                let concentrated_local = v3_executor.is_some()
                    || matching_backend.is_some_and(|backend| backend.covers_mixed_pool(pool));
                let singleton = v4_execution::configuration(&api.config.config.api, pool);
                let curve_ng = curve_ng_execution::executor(&api, pool);
                let v4_template = available && singleton.is_some();
                let curve_ng_template = available && curve_ng.is_some();
                let trident_template = available && trident_executor.is_some();
                let trident_local = available && trident_executor.is_some_and(|executor| {
                    api.config.config.simulation.evm_allowed_targets(&configured.key).contains(&executor.contract.address)
                        && evm_backend.is_some_and(|backend| {
                            backend.matches_snapshot(&v.reference, &configured.genesis_hash)
                                && !backend.has_op_source()
                                && backend.covers_trident_pool(pool, executor)
                        })
                });
                let mut entry = json!({
                    "protocolViewId":protocol_view.view_id,
                    "capabilities":capability,
                    "poolId": pool.pool_id,
                    "protocol": pool.protocol,
                    "adapterVersion": pool.adapter_version,
                    "token0": pool.token0,
                    "token1": pool.token1,
                    "quoteModes": quote_modes,
                    "mixedExactOutEstimateEligible": quote_modes.contains("EXACT_OUT")
                        && xone_routing::exact_out::mixed_estimate_protocol(&configured.key, &pool.protocol),
                    "exactOutCombinationEligibility": chain_capabilities::combination_eligibility(
                        pool, capability, &api.config.config.routing, reason,
                        quote_modes.contains("EXACT_OUT"),
                    ),
                    "exactOutRequiresFirstHop": quote_modes.contains("EXACT_OUT")
                        && xone_routing::exact_out::curve_ng_uses_external_state(pool),
                    "estimateOnlyQuoteModes": estimate_only_quote_modes,
                    "tokenBehaviorCapability": pool.token_capability(),
                    "directions": directions,
                    "available": available,
                    "unavailableReason": reason,
                    "transactionBuildEndpoint":(v4_template || curve_ng_template || trident_template).then_some("/v1/quotes/{id}/build"),
                    "execution": {"evmIndependentLocalSimulation":evm_local || trident_local,"evmPreparation":evm_preparation,"evmPreparationEndpoint":if evm_preparation{Some("/v1/quotes/{id}/prepare-evm")}else{None},"quote": available, "preparation": available && capability.execution_preparation && !configured.rpc_urls.is_empty(), "unsignedPlan": available && capability.unsigned_transaction && !configured.rpc_urls.is_empty(), "rpcSimulation": available && capability.rpc_simulation && !configured.rpc_urls.is_empty(), "createDestinationAta":available && capability.account_creation && !configured.rpc_urls.is_empty(), "wrapSourceSol": available && capability.native_funding && !configured.rpc_urls.is_empty() && (pool.token0 == xone_domain::pump_amm::WSOL || pool.token1 == xone_domain::pump_amm::WSOL), "unwrapDestinationSol": available && capability.native_funding && !configured.rpc_urls.is_empty() && (pool.token0 == xone_domain::pump_amm::WSOL || pool.token1 == xone_domain::pump_amm::WSOL), "walletSubmission":wallet_submission,"receiptTracking":api.receipts.is_some(),"independentLocalSimulation":local_sbf,"simulation": false},
                });
                if admission.is_admin() && available && configured.rpc_urls.len() == 1
                    && configured.key == pool.chain_key && direct_v2_preparation::available(&api, pool)
                {
                    entry["execution"]["directV2Preparation"] = true.into();
                    entry["execution"]["directV2PreparationEndpoint"] =
                        direct_v2_preparation::ENDPOINT.into();
                    entry["execution"]["directV2Router"] =
                        direct_v2_preparation::describe_router(&api, pool).map_err(failure)?;
                }
                if evm_preparation {
                    entry["execution"]["evmRouter"] =
                        evm_preparation::describe_router(&api, pool).map_err(failure)?;
                }
                if pancake_refresh {
                    entry["execution"]["pancakeBlockContextRefresh"] = true.into();
                    if discovery_possible {
                        entry["execution"]["pancakeStorageDiscovery"] = true.into();
                        if discovery_required {
                            entry["execution"]["pancakeStorageDiscoveryRequired"] = true.into();
                        }
                        if prepared_code {
                            entry["execution"]["pancakePreparedCodeRequired"] = true.into();
                        }
                    }
                }
                if pancake_local || pancake_refresh {
                    entry["execution"]["localSimulationModel"] =
                        xone_simulation::evm_fixture::PANCAKE_V3_SIMULATOR_VERSION.into();
                }
                if estimate_only_quote_modes.contains(&"EXACT_OUT") {
                    if let Some(reason) = xone_routing::exact_out::missing_funded_state(pool) {
                        entry["estimateOnlyExactOutReason"] = reason.into();
                    }
                }
                entry["execution"]["solanaAtomicRoutePreparation"] = (available
                    && configured.key.starts_with("solana:")
                    && !configured.rpc_urls.is_empty()
                    && xone_domain::protocols::solana_atomic_swap_program(&pool.protocol).is_some())
                .into();
                entry["execution"]["solanaAtomicRouteSimulation"] =
                    (entry["execution"]["solanaAtomicRoutePreparation"] == true
                        && local_sbf
                        && api.solana_sbf.as_ref().is_some_and(|engine| engine.uses_rpc_capture()))
                    .into();
                entry["execution"]["solanaVerifiedQuote"] = (solana_verified_bank && local_sbf).into();
                if concentrated_local {
                    entry["execution"]["evmIndependentLocalSimulation"] = true.into();
                    if let Some(executor) = v3_executor.filter(|e| {
                        admission.allows_verification("FAST")
                            && matching_backend
                                .is_some_and(|backend| backend.supports_v3_template())
                            && api
                                .config
                                .config
                                .simulation
                                .evm_allowed_targets(&configured.key)
                                .contains(&e.target)
                    }) {
                        entry["execution"]["v3LocalBuild"] = router_build::describe_v3(pool, executor)
                            .map_err(failure)?;
                        if admission.is_admin() {
                            entry["execution"]["v3SignedCheck"] = true.into();
                        }
                        entry["transactionBuildEndpoint"] = "/v1/quotes/{id}/build".into();
                    }
                    if let Some(version) = evm_backend.and_then(|backend| {
                        backend
                            .fixture()
                            .execution_environment
                            .restricted_v3_version()
                    }) {
                        entry["execution"]["localSimulationModel"] = version.into();
                    }
                    if evm_backend.is_some_and(|backend| {
                        backend.has_op_source() || (api.config.config.simulation.evm_fork_verified(
                            &configured.key,
                            &backend.fixture().execution_environment.fork,
                        ) && !configured.rpc_urls.is_empty())
                    }) {
                        entry["transactionBuildEndpoint"] = "/v1/quotes/{id}/build".into();
                    }
                }
                if available {
                    if let Some((executor, tokens)) = singleton {
                        v4_execution::describe_executor(&mut entry["execution"], pool, executor, tokens)
                            .map_err(failure)?;
                    }
                    if let Some(executor) = curve_ng {
                        curve_ng_execution::describe_executor(&mut entry["execution"], pool, executor)
                            .map_err(failure)?;
                    }
                }
                if available && trident {
                    if let Some(executor) = trident_executor {
                        trident_execution::describe_executor(&mut entry["execution"], pool, executor)
                            .map_err(failure)?;
                    }
                    let (numerator, denominator) =
                        xone_protocol_math::trident_constant_product::spot_price(pool)
                            .map_err(failure)?;
                    entry["spotPrice"] = json!({
                        "baseToken": pool.token0,
                        "quoteToken": pool.token1,
                        "numerator": numerator.to_string(),
                        "denominator": denominator.to_string(),
                        "unit": "QUOTE_ATOMS_PER_BASE_ATOM",
                        "method": "FEE_FREE_RESERVE_RATIO",
                        "snapshotBlock": v.reference.block,
                    });
                }
                // Keep the protocol's static capabilities separate from
                // execution endpoints available to this principal.
                if !admission.is_admin() {
                    for field in [
                        "preparation", "unsignedPlan", "rpcSimulation", "createDestinationAta",
                        "wrapSourceSol", "unwrapDestinationSol", "walletSubmission", "receiptTracking",
                        "independentLocalSimulation", "solanaAtomicRoutePreparation",
                        "solanaAtomicRouteSimulation",
                    ] {
                        entry["execution"][field] = false.into();
                    }
                }
                pools.push(entry);
            }
        }
        let protocols = pools
            .iter()
            .filter(|pool| pool["available"] == true)
            .filter_map(|pool| pool.get("protocol").and_then(Value::as_str))
            .collect::<std::collections::BTreeSet<_>>();
        let (view_id, graph_version, snapshot_ref, pool_count) =
            view.as_ref()
                .map_or((Value::Null, Value::Null, Value::Null, 0usize), |v| {
                    (
                        json!(v.view_id),
                        json!(v.graph_version),
                        json!(v.reference),
                        v.pools.len(),
                    )
                });
        let protocol_views = view.as_ref().map_or_else(Vec::new, |v| {
            v.protocol_views
                .values()
                .map(|p| {
                    let mut data = serde_json::to_value(p).expect("protocol view serialization");
                    data["valid"] = json!(ready && p.is_valid());
                    data["ready"] =
                        json!(ready && p.is_valid() && !p.available_pool_ids.is_empty());
                    data
                })
                .collect::<Vec<_>>()
        });
        let mut chain = json!({
            "protocolViews":protocol_views,
            "chainKey": configured.key,
            "ownerService": configured.owner_service,
            "ready": ready,
            "viewId": view_id,
            "graphVersion": graph_version,
            "snapshotRef": snapshot_ref,
            "poolCount": pool_count,
            "protocols": protocols.into_iter().collect::<Vec<_>>(),
            "tokens": tokens.into_iter().collect::<Vec<_>>(),
            "pools": pools,
        });
        if admission.is_admin() && api.config.config.api.evm_preparation.contains_key(&configured.key) {
            if let Some(v) = &view {
                // Both Router02 bindings commit to the entire view, including excluded pools.
                let mut ordered = v.pools.iter().collect::<Vec<_>>();
                ordered.sort_by(|a, b| a.pool_id.cmp(&b.pool_id));
                chain["evmPoolStateHash"] = hash(&ordered).map_err(failure)?.into();
            }
        }
        chains.push(chain);
    }
    Ok(Json(json!({
        "protocolCatalog": xone_protocol_math::capabilities::catalog(),
        "chains": chains,
        "engineVersion": EXACT_IN_ENGINE,
        "economicPolicyHash": api.config.economic_hash,
        "searchPolicyHash": api.search_policy_hash().map_err(failure)?,
        "limits": api.search_policy_limits()
    })))
}

fn admit_quote_plan<T>(plan: Result<T>) -> Result<Option<T>> {
    match plan {
        Ok(plan) => Ok(Some(plan)),
        Err(error) if matches!(
            error.0.as_str(),
            "V4_SINGLE_AMOUNT_RANGE"
                | "EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"
                | "EXACT_IN_SOLANA_AMOUNT_WIDTH"
                | "EXACT_OUT_SOLANA_AMOUNT_WIDTH"
        ) => Ok(None),
        Err(error) => Err(error),
    }
}

#[test]
fn quote_admission_filters_plan_specific_errors_and_propagates_invariant_failures() {
    for code in [
        "V4_SINGLE_AMOUNT_RANGE",
        "EXACT_OUT_EXECUTION_ACCOUNT_ALIAS",
        "EXACT_IN_SOLANA_AMOUNT_WIDTH",
        "EXACT_OUT_SOLANA_AMOUNT_WIDTH",
    ] {
        assert!(admit_quote_plan::<()>(Err(err(code))).unwrap().is_none());
    }
    assert_eq!(
        admit_quote_plan::<()>(Err(err("EXACT_IN_INVALID_ALLOCATION"))).unwrap_err().0,
        "EXACT_IN_INVALID_ALLOCATION"
    );
}

fn allocation_search_error(
    error: xone_domain::Error,
    search_truncated: bool,
    traversal_truncated: bool,
    insufficient_tick_data: bool,
) -> xone_domain::Error {
    // Allocation can also reach its evaluation cap after candidate search
    // ran out of traversal work. Keep the specific reason in that case.
    if traversal_truncated && error.0 == "BUDGET_EXHAUSTED" {
        return err("TRAVERSAL_BUDGET_EXHAUSTED");
    }
    if search_truncated
        && matches!(
            error.0.as_str(),
            "NO_ROUTE" | "NO_EXECUTABLE_ALLOCATION" | "EXACT_OUT_MAX_INPUT" | "SIMULATION_FAILED"
        )
    {
        return err(if traversal_truncated {
            "TRAVERSAL_BUDGET_EXHAUSTED"
        } else {
            "BUDGET_EXHAUSTED"
        });
    }
    if insufficient_tick_data && error.0 == "NO_ROUTE" {
        return err("INSUFFICIENT_TICK_DATA");
    }
    error
}

#[test]
fn missing_tick_evidence_does_not_override_budget_or_max_input() {
    assert_eq!(allocation_search_error(err("NO_ROUTE"), false, false, false).0, "NO_ROUTE");
    assert_eq!(allocation_search_error(err("NO_ROUTE"), false, false, true).0, "INSUFFICIENT_TICK_DATA");
    assert_eq!(allocation_search_error(err("NO_ROUTE"), true, false, true).0, "BUDGET_EXHAUSTED");
    for reason in ["EXACT_OUT_MAX_INPUT", "NO_EXECUTABLE_ALLOCATION"] {
        assert_eq!(allocation_search_error(err(reason), false, false, true).0, reason);
    }
}

#[test]
fn truncated_candidate_search_cannot_conclude_that_every_route_reverts() {
    let failure = || err("SIMULATION_FAILED");
    assert_eq!(
        allocation_search_error(failure(), true, false, true).0,
        "BUDGET_EXHAUSTED"
    );
    assert_eq!(
        allocation_search_error(failure(), false, false, true).0,
        "SIMULATION_FAILED"
    );
    assert_eq!(
        allocation_search_error(err("CANDIDATE_COST_BINDING"), true, true, true).0,
        "CANDIDATE_COST_BINDING"
    );
    assert_eq!(
        allocation_search_error(err("BUDGET_EXHAUSTED"), true, true, true).0,
        "TRAVERSAL_BUDGET_EXHAUSTED"
    );
}

fn candidate_traversal_budget(
    usage: Option<xone_protocol_math::work_budget::TraversalUsage>,
) -> Value {
    usage.map_or(Value::Null, |usage| {
        json!({
            "maxTouchedTicks": usage.limit,
            "consumedSteps": usage.consumed,
            "budgetExhausted": usage.exhausted,
        })
    })
}

fn publish_history_gap_quality(view: &QuoteView, quality: &mut Value) {
    quality["historyGaps"] = json!(view.history_gaps);
    if let Some(archive) = &view.history_gap_archive {
        quality["historyGapArchive"] = json!(archive);
    }
}

fn publish_traversal_budget(
    quality: &mut Value,
    usage: xone_protocol_math::work_budget::TraversalUsage,
) {
    if usage.exhausted {
        quality["budgetExhausted"] = true.into();
    }
    quality["traversalBudget"] = json!({
        "version": 1,
        "maxTouchedTicks": usage.limit,
        "consumedSteps": usage.consumed,
        "budgetExhausted": usage.exhausted,
        "candidatePolicy": xone_routing::CANDIDATE_TRAVERSAL_POLICY,
        "counting": xone_protocol_math::work_budget::COUNTING_RULE,
    });
}

async fn chain_status(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit(&headers, Bucket::Internal)?;
    let view = api.replica.view(&chain).map_err(failure)?;
    let ready = api.check_view(&view).is_ok();
    Ok(Json(
        json!({"chain_key":chain,"ready":ready,"readiness_scope":"LOCAL_QUOTE_SCOPE","snapshot_ref":view.reference,"quote_view_id":view.view_id,"graph_version":view.graph_version,"scope_pool_count":view.pools.len(),"recovery":api.recovery_status(&chain, ready.then_some(&*view))}),
    ))
}
async fn config(
    State(api): State<Api>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit(&headers, Bucket::Internal)?;
    Ok(Json(
        json!({"release":api.config.release,"public_hash":api.config.public_hash,"economic_hash":api.config.economic_hash}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReloadNativeValuation {}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeValuationScope {
    chain_key: Option<String>,
}
async fn native_publication(
    State(api): State<Api>,
    headers: HeaderMap,
    Query(scope): Query<NativeValuationScope>,
    Json(command): Json<transaction_economics::PublicationCommand>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit(&headers, Bucket::Internal)?;
    api.native_publication(scope.chain_key.as_deref(), command)
        .await
        .map(Json)
        .map_err(failure)
}
async fn reload_native_valuation(
    State(api): State<Api>,
    headers: HeaderMap,
    Query(scope): Query<NativeValuationScope>,
    Json(_request): Json<ReloadNativeValuation>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit(&headers, Bucket::Internal)?;
    api.native_publication(scope.chain_key.as_deref(), transaction_economics::PublicationCommand::Reload)
        .await.map(Json).map_err(failure)
}
async fn ready(State(api): State<Api>) -> impl IntoResponse {
    let ready = api.replica.chains().iter().any(|k| {
        api.replica
            .view(k)
            .is_ok_and(|v| api.check_view(&v).is_ok())
    });
    (
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(json!({"ready":ready,"scope":"LOCAL_QUOTE_SCOPE"})),
    )
}
async fn metrics(State(api): State<Api>) -> String {
    let modes = api.metrics.modes.prometheus() + &api.metrics.quality.prometheus()
        + &api.metrics.final_checks.prometheus();
    let simulation = format!("xone_simulation_started_total {}\nxone_simulation_success_total {}\nxone_simulation_failed_total {}\nxone_simulation_busy_total {}\n", api.metrics.simulation_started.load(Ordering::Relaxed),api.metrics.simulation_success.load(Ordering::Relaxed),api.metrics.simulation_failed.load(Ordering::Relaxed),api.metrics.simulation_busy.load(Ordering::Relaxed));
    let capacity = format!(
        "xone_log_write_errors_total {}\n\
         xone_quote_trace_attempted_total {}\n\
         xone_quote_trace_sampled_out_total {}\n\
         xone_quote_compute_capacity_rejected_total{{scope=\"chain\"}} {}\n\
         xone_quote_compute_capacity_rejected_total{{scope=\"process\"}} {}\n\
         xone_quote_compute_queue_waiting {}\n\
         xone_quote_compute_queue_total{{result=\"admitted\"}} {}\n\
         xone_quote_compute_queue_total{{result=\"joined\"}} {}\n\
         xone_quote_compute_queue_total{{result=\"timeout\"}} {}\n\
         xone_quote_compute_queue_total{{result=\"full\"}} {}\n\
         xone_quote_compute_queue_total{{result=\"cancelled\"}} {}\n\
         xone_quote_refresh_total{{result=\"started\"}} {}\n\
         xone_quote_refresh_total{{result=\"published\"}} {}\n\
         xone_quote_refresh_total{{result=\"failed\"}} {}\n\
         xone_quote_refresh_total{{result=\"skipped\"}} {}\n\
         xone_quote_estimate_started_total {}\n\
         xone_quote_estimate_joined_total {}\n",
        api.logger.counters.write_errors.load(Ordering::Relaxed),
        api.metrics.trace_attempted.load(Ordering::Relaxed),
        api.metrics.trace_skipped.load(Ordering::Relaxed),
        api.metrics.quote_chain_capacity_rejected.load(Ordering::Relaxed),
        api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed),
        api.metrics.quote_queue_waiting.load(Ordering::Relaxed),
        api.metrics.quote_queue_admitted.load(Ordering::Relaxed),
        api.metrics.quote_queue_joined.load(Ordering::Relaxed),
        api.metrics.quote_queue_timeout.load(Ordering::Relaxed),
        api.metrics.quote_queue_full.load(Ordering::Relaxed),
        api.metrics.quote_queue_cancelled.load(Ordering::Relaxed),
        api.metrics.refresh_started.load(Ordering::Relaxed),
        api.metrics.refresh_published.load(Ordering::Relaxed),
        api.metrics.refresh_failed.load(Ordering::Relaxed),
        api.metrics.refresh_skipped.load(Ordering::Relaxed),
        api.metrics.estimate_started.load(Ordering::Relaxed),
        api.metrics.estimate_joined.load(Ordering::Relaxed),
    );
    api.recovery_prometheus() + &modes + &simulation + &capacity + &format!("xone_quote_requests_total {}\nxone_quote_success_total {}\nxone_quote_failed_total {}\nxone_quote_rate_limited_total {}\nxone_quote_refresh_retries_total {}\nxone_log_dropped_total {}\n",api.metrics.requests.load(Ordering::Relaxed),api.metrics.succeeded.load(Ordering::Relaxed),api.metrics.failed.load(Ordering::Relaxed),api.metrics.rate_limited.load(Ordering::Relaxed),api.metrics.refresh_retries.load(Ordering::Relaxed),api.logger.counters.dropped.load(Ordering::Relaxed))
}
pub async fn run(config: ConfigSnapshot) -> Result<()> {
    let api = Api::new(config)?;
    let listener = tokio::net::TcpListener::bind(&api.config.config.api.listen)
        .await
        .map_err(|_| err("HTTP_LISTENER_FAILED"))?;
    serve(api, listener, shutdown()).await
}

pub(crate) async fn serve(
    mut api: Api,
    listener: tokio::net::TcpListener,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    // Bind both listeners before starting recovery or cache maintenance.
    let peer = match &api.config.config.api.checkpoint_peer {
        Some(peer) => {
            let config = peer.tls.server_config(&api.config.root)?;
            let tcp = tokio::net::TcpListener::bind(&peer.listen)
                .await
                .map_err(|_| err("CHECKPOINT_PEER_LISTENER_FAILED"))?;
            Some((
                xone_http_tls::TlsListener::new(tcp, config),
                peer_checkpoint::private_handler(api.clone(), &peer.auth_token),
            ))
        }
        None => None,
    };
    let mut tasks = cache_gc::BackgroundTasks(Vec::new());
    api.start_quote_refresh(&mut tasks);
    let poll_interval = Duration::from_millis(api.config.config.journal.poll_interval_ms);
    for chain in &api.config.config.chains {
        let sync = api.clone();
        let key = chain.key.clone();
        tasks.0.push(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(poll_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let child = sync.child_sync(&key);
            let mut cooldown = Instant::now();
            loop {
                let tick = ticker.tick().await;
                let next = tick + poll_interval;
                sync.sync_chain(&key, Some(next)).await;
                if let Some(state) = child {
                    if tokio::time::timeout_at(next, state.live_hints.wake.notified()).await.is_ok() {
                        sync.sync_child_hint(&key, state, next, &mut cooldown).await;
                    }
                }
            }
        }));
    }
    let maintenance = api.clone();
    tasks.0.push(tokio::spawn(async move {
        maintenance.maintain_cached_views().await
    }));
    let result = if let Some((private_listener, private_routes)) = peer {
        serve_with_checkpoint_peer(
            listener,
            api.handler(),
            private_listener,
            private_routes,
            signal,
        )
        .await
    } else {
        axum::serve(listener, api.handler())
            .with_graceful_shutdown(signal)
            .await
            .map_err(|_| err("HTTP_SERVER_FAILED"))
    };
    tasks.stop().await;
    api.logger.flush();
    result
}

async fn serve_with_checkpoint_peer(
    public_listener: tokio::net::TcpListener,
    public_routes: Router,
    private_listener: xone_http_tls::TlsListener,
    private_routes: Router,
    signal: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let (stop, public_stop) = tokio::sync::watch::channel(false);
    let private_stop = stop.subscribe();
    let public = async {
        axum::serve(public_listener, public_routes)
            .with_graceful_shutdown(wait_for_listener_stop(public_stop))
            .await
            .map_err(|_| err("HTTP_SERVER_FAILED"))
    };
    let private = async {
        axum::serve(private_listener, private_routes)
            .with_graceful_shutdown(wait_for_listener_stop(private_stop))
            .await
            .map_err(|_| err("CHECKPOINT_PEER_SERVER_FAILED"))
    };
    tokio::pin!(public, private, signal);
    tokio::select! {
        _ = &mut signal => {
            stop.send_replace(true);
            let (public_result, private_result) = tokio::join!(&mut public, &mut private);
            public_result.and(private_result)
        }
        result = &mut public => {
            stop.send_replace(true);
            result.and(private.await)
        }
        result = &mut private => {
            stop.send_replace(true);
            result.and(public.await)
        }
    }
}

async fn wait_for_listener_stop(mut stop: tokio::sync::watch::Receiver<bool>) {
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
#[path = "../tests/support/address_baseline.rs"]
mod address_baseline;

#[cfg(test)]
mod baseline_publication_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn reference() -> xone_domain::SnapshotRef {
        serde_json::from_str::<xone_domain::Snapshot>(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        ))
        .unwrap()
        .reference
    }

    fn quote_snapshot() -> Snapshot {
        serde_json::from_value(
            serde_json::from_str::<Value>(include_str!(
                "../../../test/contracts/five-family-solana-wire.json"
            )).unwrap()["snapshot"].clone(),
        ).unwrap()
    }

    fn quote_request(snapshot: &Snapshot) -> Value {
        let pool = &snapshot.pools[0];
        json!({
            "chainKey": snapshot.reference.block.chain_key,
            "kind": "EXACT_IN",
            "sellToken": pool.token0,
            "buyToken": pool.token1,
            "sellAmount": "1000",
            "caller": "",
            "recipient": "",
            "slippageBps": 100,
            "verification": "FAST"
        })
    }

    #[test]
    fn parses_only_chain_not_ready_bank_publication_with_complete_reference() {
        let reference = reference();
        let body = serde_json::to_vec(&json!({
            "error": "CHAIN_NOT_READY",
            "publication": { "kind": "BANK", "publishedRef": reference }
        }))
        .unwrap();
        assert_eq!(parse_baseline_publication(&body), Some(reference.clone()));

        for body in [
            json!({"error":"OWNER_BASELINE_503"}),
            json!({"error":"CHAIN_NOT_READY","publication":{"kind":"JOURNAL","publishedRef":reference}}),
            json!({"error":"CHAIN_NOT_READY","publication":{"kind":"BANK","publishedRef":{}}}),
        ] {
            assert!(parse_baseline_publication(&serde_json::to_vec(&body).unwrap()).is_none());
        }
        assert!(parse_baseline_publication(&vec![b'x'; 4097]).is_none());
    }

    #[test]
    fn accepts_same_reference_and_strict_direct_successor_only() {
        let current = reference();
        assert!(publication_matches_view(&current, &current));

        let mut child = current.clone();
        child.journal_seq += 1;
        child.online_generation += 1;
        child.block.number_or_slot += 1;
        child.block.parent_hash = current.block.hash.clone();
        child.block.hash = format!("{}-next", current.block.hash);
        child.block.timestamp_ms += 1;
        assert!(publication_matches_view(&current, &child));

        child.online_generation = current.online_generation;
        assert!(publication_matches_view(&current, &child));
        child.online_generation = current.online_generation + 2;
        assert!(!publication_matches_view(&current, &child));
        child.online_generation = current.online_generation.saturating_sub(1);
        assert!(!publication_matches_view(&current, &child));
        child.online_generation = current.online_generation;

        child.block.number_or_slot += 5;
        assert!(publication_matches_view(&current, &child));
        let mut fork = child.clone();
        fork.block.parent_hash.push('x');
        assert!(!publication_matches_view(&current, &fork));

        child.scope_hash.push('x');
        assert!(!publication_matches_view(&current, &child));
    }

    #[test]
    fn direct_successor_rejects_each_identity_or_lineage_change() {
        let current = reference();
        let mut child = current.clone();
        child.journal_seq += 1;
        child.online_generation += 1;
        child.block.number_or_slot += 1;
        child.block.parent_hash = current.block.hash.clone();
        child.block.hash.push('x');
        child.block.timestamp_ms += 1;
        for mutate in [
            |r: &mut xone_domain::SnapshotRef| r.canonical_epoch += 1,
            |r: &mut xone_domain::SnapshotRef| r.schema_version += 1,
            |r: &mut xone_domain::SnapshotRef| r.adapter_set_hash.push('x'),
            |r: &mut xone_domain::SnapshotRef| r.writer_epoch += 1,
            |r: &mut xone_domain::SnapshotRef| r.owner_service.push('x'),
            |r: &mut xone_domain::SnapshotRef| r.owner_assignment_version += 1,
            |r: &mut xone_domain::SnapshotRef| r.scope_hash.push('x'),
            |r: &mut xone_domain::SnapshotRef| r.block.timestamp_ms = 0,
            |r: &mut xone_domain::SnapshotRef| r.block.parent_hash.push('x'),
        ] {
            let mut invalid = child.clone();
            mutate(&mut invalid);
            assert!(!publication_matches_view(&current, &invalid));
        }
    }

    #[test]
    fn child_sync_is_limited_to_single_http_solana_source() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls.truncate(1);
        config.config.journal.transport = "http-development".into();
        let mut api = Api::new(config).unwrap();
        assert!(api.child_sync("solana:localnet").is_some());
        assert!(api.child_sync("evm:1").is_none());
        Arc::make_mut(&mut api.config).config.journal.source_urls.push("http://other".into());
        assert!(api.child_sync("solana:localnet").is_none());
        Arc::make_mut(&mut api.config).config.journal.source_urls.pop();
        Arc::make_mut(&mut api.config).config.journal.transport = "kafka".into();
        assert!(api.child_sync("solana:localnet").is_none());
    }

    #[test]
    fn retention_uses_state_age_not_baseline_age() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.startup.max_baseline_age_ms = 1_000;
        config.config.routing.max_state_age_ms = 10_000;
        config.config.journal.source_urls.truncate(1);
        let api = Api::new(config).unwrap();
        let mut parent: Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        )).unwrap();
        parent.reference.block.timestamp_ms = now_ms().saturating_sub(5_000);
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        assert!(api.can_retain_view(&chain, &parent.reference));
    }

    fn child_snapshot(parent: &Snapshot) -> Snapshot {
        let mut child = parent.clone();
        child.reference.journal_seq += 1;
        child.reference.online_generation += 1;
        child.reference.block.number_or_slot += 1;
        child.reference.block.parent_hash = parent.reference.block.hash.clone();
        child.reference.block.hash = "11111111111111111111111111111114".into();
        // Solana pool accounts bind their Bank timestamp at whole-second precision.
        child.reference.block.timestamp_ms = parent.reference.block.timestamp_ms + 1_000;
        for pool in &mut child.pools {
            if let Some(orca) = pool.orca_whirlpool.as_mut() {
                orca.bank_slot = child.reference.block.number_or_slot;
                orca.bank_unix_timestamp = child.reference.block.timestamp_ms / 1_000;
            }
            if let Some(raydium) = pool.raydium_clmm.as_mut() {
                raydium.bank_slot = child.reference.block.number_or_slot;
                raydium.bank_unix_timestamp = child.reference.block.timestamp_ms / 1_000;
            }
            if let Some(raydium) = pool.raydium_cpmm.as_mut() {
                raydium.bank_slot = child.reference.block.number_or_slot;
                raydium.bank_unix_timestamp = child.reference.block.timestamp_ms / 1_000;
            }
        }
        child.reference.scope_hash = xone_domain::scope_hash(&child.pools).unwrap();
        let adapters: Vec<_> = child
            .pools
            .iter()
            .map(|pool| pool.adapter_version.clone())
            .collect();
        child.reference.adapter_set_hash = xone_domain::hash(&adapters).unwrap();
        child
    }

    fn quote_parent() -> Snapshot {
        quote_snapshot()
    }

    fn child_record(child: &Snapshot) -> Record {
        Record {
            reference: child.reference.clone(),
            kind: "BLOCK_COMMIT".into(),
            record_id: String::new(),
            payload_hash: xone_domain::hash(&child.pools).unwrap(),
            pools: child.pools.clone(),
            normalized_facts: None,
        }
    }

    async fn retain_http_view(
        api: &Api,
        body: &Arc<Mutex<Vec<u8>>>,
        chain: &str,
        parent: &Snapshot,
    ) {
        *body.lock().unwrap() = serde_json::to_vec(&json!({
            "error":"CHAIN_NOT_READY",
            "publication":{"kind":"BANK","publishedRef":parent.reference}
        })).unwrap();
        api.replica.install_baseline(parent.clone()).unwrap();
        assert!(matches!(api.sync_http(chain).await, Some(HttpSyncOutcome::Retained(_))));
        assert!(api.replica.view(chain).is_ok());
    }

    async fn assert_http_not_ready(api: &Api) {
        assert_http_not_ready_for_chain(api, "solana:localnet").await;
    }

    async fn assert_http_not_ready_for_chain(api: &Api, chain: &str) {
        let (sell, buy) = if chain.starts_with("solana:") {
            (bs58::encode([1u8; 32]).into_string(), bs58::encode([2u8; 32]).into_string())
        } else {
            (address_baseline::A.to_owned(), address_baseline::B.to_owned())
        };
        let request = Request::post("/v1/quote")
            .header("authorization", format!("Bearer {}", api.config.token))
            .header("content-type", "application/json")
            .body(Body::from(json!({
                "chainKey":chain, "kind":"EXACT_IN", "sellToken":sell,
                "buyToken":buy, "sellAmount":"1", "caller":"", "recipient":"",
                "slippageBps":100, "verification":"FAST"
            }).to_string())).unwrap();
        let response = api.handler().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["error"], "CHAIN_NOT_READY");
    }

    #[tokio::test]
    async fn http_publication_proof_retains_quote_and_early_retry_installs_child() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source.clone()];
        config.config.journal.poll_interval_ms = 1;
        let api = Api::new(config).unwrap();
        let parent = quote_parent();
        let child = child_snapshot(&parent);
        let record = child_record(&child);
        let calls = Arc::new(AtomicU64::new(0));
        let baseline_calls = calls.clone();
        let second_baseline_seen = Arc::new(tokio::sync::Notify::new());
        let second_baseline_seen_route = second_baseline_seen.clone();
        let release_second_baseline = Arc::new(tokio::sync::Notify::new());
        let release_second_baseline_route = release_second_baseline.clone();
        let parent_for_route = parent.clone();
        let child_for_route = child.clone();
        let record_for_route = record.clone();
        let routes = Router::new()
            .route(
                "/internal/chains/solana:localnet/baseline",
                get(move || async move {
                    let n = baseline_calls.fetch_add(1, Ordering::Relaxed);
                    let second_baseline_seen = second_baseline_seen_route.clone();
                    let release_second_baseline = release_second_baseline_route.clone();
                    let response = if n == 0 {
                        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                            "error":"CHAIN_NOT_READY",
                            "publication":{"kind":"BANK","publishedRef":parent_for_route.reference}
                        }))).into_response()
                    } else {
                        second_baseline_seen.notify_one();
                        release_second_baseline.notified().await;
                        Json(child_for_route.clone()).into_response()
                    };
                    response
                }),
            )
            .route(
                "/internal/chains/solana:localnet/journal",
                get(move || std::future::ready(Json(vec![record_for_route.clone()]))),
            );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        let sync = {
            let api = api.clone();
            let chain = chain.clone();
            tokio::spawn(async move {
                api.sync_chain(&chain, Some(tokio::time::Instant::now() + Duration::from_secs(2))).await;
            })
        };
        second_baseline_seen.notified().await;
        let request = Request::post("/v1/quote")
            .header("authorization", format!("Bearer {}", api.config.token))
            .header("content-type", "application/json")
            .body(Body::from(quote_request(&parent).to_string())).unwrap();
        let response = api.handler().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response_body = axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let response_json: Value = serde_json::from_slice(&response_body).unwrap();
        assert_eq!(response_json["snapshotRef"], json!(parent.reference));
        let reported_age = response_json["stateAgeMs"].as_u64().unwrap();
        let expected_age = now_ms().saturating_sub(parent.reference.block.timestamp_ms);
        assert!(reported_age.abs_diff(expected_age) <= 100);
        release_second_baseline.notify_one();
        sync.await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(api.replica.view(&chain).unwrap().reference, child.reference);
        server.abort();
    }

    #[tokio::test]
    async fn malformed_publication_proofs_suspend_and_return_chain_not_ready() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        let parent = quote_parent();
        let chain = parent.reference.block.chain_key.clone();
        let config = config;
        let body = Arc::new(Mutex::new(Vec::<u8>::new()));
        let response_body = body.clone();
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            get(move || {
                let body = response_body.lock().unwrap().clone();
                std::future::ready((StatusCode::SERVICE_UNAVAILABLE, body).into_response())
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        for invalid in [
            json!({"error":"CHAIN_NOT_READY"}),
            json!({"error":"CHAIN_NOT_READY","publication":{"kind":"JOURNAL","publishedRef":parent.reference}}),
            json!({"error":"CHAIN_NOT_READY","publication":{"kind":"BANK","publishedRef":{}}}),
        ] {
            let api = Api::new(config.clone()).unwrap();
            api.replica.install_baseline(parent.clone()).unwrap();
            *body.lock().unwrap() = serde_json::to_vec(&json!({
                "error":"CHAIN_NOT_READY",
                "publication":{"kind":"BANK","publishedRef":parent.reference}
            })).unwrap();
            assert!(matches!(api.sync_http(&chain).await, Some(HttpSyncOutcome::Retained(_))));
            *body.lock().unwrap() = serde_json::to_vec(&invalid).unwrap();
            api.sync_http(&chain).await;
            assert!(api.replica.view(&chain).is_err());
            assert_http_not_ready(&api).await;
            let error = api.quote_with_current_view(&chain, Admission::Admin, None, |_, _, _| {
                std::future::ready(Ok(json!({"status":200})))
            }).await.unwrap_err();
            assert_eq!(error.0, "CHAIN_NOT_READY");
        }
        server.abort();
    }

    #[tokio::test]
    async fn http_direct_successor_publication_proof_retains_parent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        let api = Api::new(config).unwrap();
        let parent = quote_parent();
        let child = child_snapshot(&parent);
        let body = json!({
            "error":"CHAIN_NOT_READY",
            "publication":{"kind":"BANK","publishedRef":child.reference}
        });
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            get(move || std::future::ready((StatusCode::SERVICE_UNAVAILABLE, Json(body.clone())).into_response())),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        assert!(matches!(api.sync_http(&chain).await, Some(HttpSyncOutcome::Retained(reference)) if reference == parent.reference));
        let quote = api.quote_with_current_view(&chain, Admission::Admin, None, |view, _, _| {
            std::future::ready(Ok(json!({"status":200,"snapshotRef":view.reference})))
        }).await.unwrap();
        assert_eq!(quote["status"], 200);
        assert_eq!(quote["snapshotRef"], json!(parent.reference));
        let request = Request::post("/v1/quote")
            .header("authorization", format!("Bearer {}", api.config.token))
            .header("content-type", "application/json")
            .body(Body::from(quote_request(&parent).to_string())).unwrap();
        let response = api.handler().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response_body = axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let response_json: Value = serde_json::from_slice(&response_body).unwrap();
        assert_eq!(response_json["snapshotRef"], json!(parent.reference));
        let reported_age = response_json["stateAgeMs"].as_u64().unwrap();
        let expected_age = now_ms().saturating_sub(parent.reference.block.timestamp_ms);
        assert!(reported_age.abs_diff(expected_age) <= 100);
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_retained_retry_does_not_leave_a_pending_chain() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        config.config.journal.poll_interval_ms = 1_000;
        let api = Api::new(config).unwrap();
        let parent: Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        )).unwrap();
        let child = child_snapshot(&parent);
        let record = child_record(&child);
        let calls = Arc::new(AtomicU64::new(0));
        let stage = Arc::new(AtomicU64::new(0));
        let first_seen = Arc::new(tokio::sync::Notify::new());
        let read_seen = Arc::new(tokio::sync::Notify::new());
        let calls_route = calls.clone();
        let stage_route = stage.clone();
        let first_seen_route = first_seen.clone();
        let read_seen_route = read_seen.clone();
        let parent_route = parent.clone();
        let child_route = child.clone();
        let record_route = record.clone();
        let routes = Router::new()
            .route("/internal/chains/solana:localnet/baseline", get(move || {
                let n = calls_route.fetch_add(1, Ordering::Relaxed);
                let stage = stage_route.load(Ordering::Relaxed);
                let parent = parent_route.clone();
                let child = child_route.clone();
                let first_seen = first_seen_route.clone();
                let read_seen = read_seen_route.clone();
                async move {
                    if n == 0 {
                        first_seen.notify_one();
                        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                            "error":"CHAIN_NOT_READY",
                            "publication":{"kind":"BANK","publishedRef":parent.reference}
                        }))).into_response();
                    }
                    if stage == 1 {
                        read_seen.notify_one();
                        std::future::pending::<()>().await;
                    }
                    Json(child).into_response()
                }
            }))
            .route("/internal/chains/solana:localnet/journal", get(move || {
                std::future::ready(Json(vec![record_route.clone()]))
            }));
        let initial_server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();

        let sleep_task = {
            let api = api.clone();
            let chain = chain.clone();
            tokio::spawn(async move {
                api.sync_chain(&chain, Some(tokio::time::Instant::now() + Duration::from_secs(5))).await;
            })
        };
        first_seen.notified().await;
        while calls.load(Ordering::Relaxed) == 1 {
            if let Ok(guard) = api.child_sync(&chain).unwrap().lock.try_lock() {
                drop(guard);
                break;
            }
            tokio::task::yield_now().await;
        }
        sleep_task.abort();
        let _ = sleep_task.await;
        assert_eq!(api.replica.view(&chain).unwrap().reference, parent.reference);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        stage.store(0, Ordering::Relaxed);
        api.sync_chain(&chain, Some(tokio::time::Instant::now() + Duration::from_secs(2))).await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(api.replica.view(&chain).unwrap().reference, child.reference);
        initial_server.abort();

        // Exercise cancellation while the second baseline request is in flight
        // with a fresh chain state.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        config.config.journal.poll_interval_ms = 1_000;
        let api = Api::new(config).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let read_stage = Arc::new(AtomicBool::new(true));
        let read_seen = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let calls_route = calls.clone();
        let read_stage_route = read_stage.clone();
        let read_seen_route = read_seen.clone();
        let release_route = release.clone();
        let parent_route = parent.clone();
        let child_route = child.clone();
        let record_route = record.clone();
        let routes = Router::new()
            .route("/internal/chains/solana:localnet/baseline", get(move || {
                let n = calls_route.fetch_add(1, Ordering::Relaxed);
                let parent = parent_route.clone();
                let child = child_route.clone();
                let read_stage = read_stage_route.clone();
                let read_seen = read_seen_route.clone();
                let release = release_route.clone();
                async move {
                    if n == 0 {
                        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                            "error":"CHAIN_NOT_READY",
                            "publication":{"kind":"BANK","publishedRef":parent.reference}
                        }))).into_response();
                    }
                    if n == 1 && read_stage.load(Ordering::Acquire) {
                        read_seen.notify_one();
                        release.notified().await;
                    }
                    Json(child).into_response()
                }
            }))
            .route("/internal/chains/solana:localnet/journal", get(move || {
                std::future::ready(Json(vec![record_route.clone()]))
            }));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        api.replica.install_baseline(parent.clone()).unwrap();
        let read_task = {
            let api = api.clone();
            let chain = chain.clone();
            tokio::spawn(async move {
                api.sync_chain(&chain, Some(tokio::time::Instant::now() + Duration::from_secs(5))).await;
            })
        };
        read_seen.notified().await;
        read_task.abort();
        let _ = read_task.await;
        assert_eq!(api.replica.view(&chain).unwrap().reference, parent.reference);
        read_stage.store(false, Ordering::Release);
        release.notify_one();
        api.sync_chain(&chain, Some(tokio::time::Instant::now() + Duration::from_secs(2))).await;
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(api.replica.view(&chain).unwrap().reference, child.reference);
        server.abort();
    }

    #[tokio::test]
    async fn publication_negative_matrix_suspends_through_http_path() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        let parent = quote_parent();
        let chain = parent.reference.block.chain_key.clone();
        let body = Arc::new(Mutex::new(Vec::<u8>::new()));
        let response_body = body.clone();
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            get(move || {
                std::future::ready((StatusCode::SERVICE_UNAVAILABLE, response_body.lock().unwrap().clone()).into_response())
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        struct MutationCase {
            name: &'static str,
            apply: fn(&mut xone_domain::SnapshotRef, &xone_domain::SnapshotRef),
        }
        let cases = [
            MutationCase { name: "older", apply: |r, _| r.journal_seq -= 1 },
            MutationCase { name: "same_height_hash", apply: |r, _| r.block.hash.push('x') },
            MutationCase { name: "journal_gap", apply: |r, parent| {
                r.journal_seq += 2;
                r.online_generation += 1;
                r.block.number_or_slot += 1;
                r.block.parent_hash = parent.block.hash.clone();
                r.block.hash.push('x');
            }},
            MutationCase { name: "generation_gap", apply: |r, parent| {
                r.journal_seq += 1;
                r.online_generation += 2;
                r.block.number_or_slot += 1;
                r.block.parent_hash = parent.block.hash.clone();
                r.block.hash.push('x');
            }},
            MutationCase { name: "generation_mismatch", apply: |r, parent| {
                r.journal_seq += 2;
                r.online_generation += 1;
                r.block.number_or_slot += 1;
                r.block.parent_hash = parent.block.hash.clone();
                r.block.hash.push('x');
            }},
            MutationCase { name: "scope", apply: |r, _| r.scope_hash.push('x') },
            MutationCase { name: "writer", apply: |r, _| r.writer_epoch += 1 },
            MutationCase { name: "canonical", apply: |r, _| r.canonical_epoch += 1 },
            MutationCase { name: "schema", apply: |r, _| r.schema_version += 1 },
            MutationCase { name: "adapter", apply: |r, _| r.adapter_set_hash.push('x') },
            MutationCase { name: "owner", apply: |r, _| r.owner_service.push('x') },
            MutationCase { name: "assignment", apply: |r, _| r.owner_assignment_version += 1 },
        ];
        for MutationCase { name, apply } in cases {
            let api = Api::new(config.clone()).unwrap();
            retain_http_view(&api, &body, &chain, &parent).await;
            let mut published = parent.reference.clone();
            apply(&mut published, &parent.reference);
            *body.lock().unwrap() = serde_json::to_vec(&json!({
                "error":"CHAIN_NOT_READY",
                "publication":{"kind":"BANK","publishedRef":published}
            })).unwrap();
            api.sync_http(&chain).await;
            assert!(api.replica.view(&chain).is_err(), "{name}");
            assert_http_not_ready(&api).await;
        }

        let api = Api::new(config.clone()).unwrap();
        retain_http_view(&api, &body, &chain, &parent).await;
        let state = api.child_sync(&chain).unwrap();
        state.applying_barrier.store(true, Ordering::Release);
        api.sync_http(&chain).await;
        assert!(api.replica.view(&chain).is_err(), "applying barrier");
        assert_http_not_ready(&api).await;

        let api = Api::new(config.clone()).unwrap();
        retain_http_view(&api, &body, &chain, &parent).await;
        let state = api.child_sync(&chain).unwrap();
        state.observed_revocation_seq.store(parent.reference.journal_seq, Ordering::Release);
        api.sync_http(&chain).await;
        assert!(api.replica.view(&chain).is_err(), "revocation floor");
        assert_http_not_ready(&api).await;

        let api = Api::new(config.clone()).unwrap();
        retain_http_view(&api, &body, &chain, &parent).await;
        *body.lock().unwrap() = vec![b'{'];
        api.sync_http(&chain).await;
        assert!(api.replica.view(&chain).is_err(), "malformed");
        assert_http_not_ready(&api).await;

        let api = Api::new(config.clone()).unwrap();
        retain_http_view(&api, &body, &chain, &parent).await;
        *body.lock().unwrap() = vec![b'x'; 4097];
        api.sync_http(&chain).await;
        assert!(api.replica.view(&chain).is_err(), "oversized");
        assert_http_not_ready(&api).await;

        let mut api = Api::new(config.clone()).unwrap();
        retain_http_view(&api, &body, &chain, &parent).await;
        Arc::make_mut(&mut api.config).config.routing.max_state_age_ms = 1;
        api.sync_http(&chain).await;
        assert!(api.replica.view(&chain).is_err(), "expired view");
        assert_http_not_ready(&api).await;

        let api = Api::new(config.clone()).unwrap();
        retain_http_view(&api, &body, &chain, &parent).await;
        api.replica.suspend(&chain);
        assert!(!api.can_retain_view(&chain, &parent.reference));
        api.sync_http(&chain).await;
        assert!(api.replica.view(&chain).is_err(), "suspended proof");
        assert_http_not_ready(&api).await;

        let multi_config = config.clone();
        let mut multi = Api::new(multi_config).unwrap();
        retain_http_view(&multi, &body, &chain, &parent).await;
        let source_copy = multi.config.config.journal.source_urls[0].clone();
        Arc::make_mut(&mut multi.config).config.journal.source_urls.push(source_copy);
        multi.sync_http(&chain).await;
        assert!(multi.replica.view(&chain).is_err(), "multi-source proof");
        assert_http_not_ready(&multi).await;
        server.abort();
    }

    #[test]
    fn publication_rejects_reorg_pending() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls.truncate(1);
        let api = Api::new(config).unwrap();
        let parent: Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        )).unwrap();
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        let mut barrier = parent.clone();
        barrier.reference.canonical_epoch += 1;
        barrier.reference.journal_seq += 1;
        api.replica.apply(Record {
            reference: barrier.reference,
            kind: "REORG_BEGIN".into(),
            record_id: String::new(),
            payload_hash: xone_domain::hash(&barrier.pools).unwrap(),
            pools: barrier.pools,
            normalized_facts: None,
        }).unwrap();
        assert!(api.replica.reorg_pending(&chain).unwrap());
        assert!(!api.can_retain_view(&chain, &parent.reference));
    }

    #[tokio::test]
    async fn retained_then_revocation_log_suspends() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        config.config.journal.source_urls = vec![source];
        config.config.journal.poll_interval_ms = 1;
        let api = Api::new(config).unwrap();
        let parent: Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        )).unwrap();
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        let mut target = parent.clone();
        target.reference.journal_seq += 1;
        let revocation = Record {
            reference: target.reference.clone(),
            kind: "ONLINE_SCOPE_REVOKED".into(),
            record_id: String::new(),
            payload_hash: xone_domain::hash(&target.pools).unwrap(),
            pools: target.pools.clone(),
            normalized_facts: None,
        };
        let calls = Arc::new(AtomicU64::new(0));
        let calls_route = calls.clone();
        let target_route = target.clone();
        let revocation_route = revocation.clone();
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            get(move || {
                let n = calls_route.fetch_add(1, Ordering::Relaxed);
                let target = target_route.clone();
                std::future::ready(if n == 0 {
                    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                        "error":"CHAIN_NOT_READY",
                        "publication":{"kind":"BANK","publishedRef":serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap().reference}
                    }))).into_response()
                } else {
                    Json(target).into_response()
                })
            }),
        ).route(
            "/internal/chains/solana:localnet/journal",
            get(move || std::future::ready(Json(vec![revocation_route.clone()]))),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let state = api.child_sync(&chain).unwrap();
        let reference = api.replica.view(&chain).unwrap().reference.clone();
        assert!(matches!(api.sync_http(&chain).await, Some(HttpSyncOutcome::Retained(_))));
        api.retry_retained_owner(&chain, state, tokio::time::Instant::now() + Duration::from_secs(1), &reference).await;
        assert!(api.replica.view(&chain).is_err());
        assert_http_not_ready(&api).await;
        server.abort();
    }

    #[tokio::test]
    async fn retained_network_failure_suspends() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        config.config.journal.source_urls = vec![source];
        config.config.journal.poll_interval_ms = 1;
        let api = Api::new(config).unwrap();
        let parent: Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        )).unwrap();
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent).unwrap();
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            get(|| std::future::ready((StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                "error":"CHAIN_NOT_READY",
                "publication":{"kind":"BANK","publishedRef":serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap().reference}
            }))).into_response())),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let state = api.child_sync(&chain).unwrap();
        let reference = api.replica.diagnostic_view(&chain).unwrap().reference.clone();
        assert!(matches!(api.sync_http(&chain).await, Some(HttpSyncOutcome::Retained(_))));
        server.abort();
        api.retry_retained_owner(&chain, state, tokio::time::Instant::now() + Duration::from_secs(1), &reference).await;
        assert!(api.replica.view(&chain).is_err());
        assert_http_not_ready(&api).await;
    }

    #[tokio::test]
    async fn retained_retry_requires_chain_lock() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        config.config.journal.poll_interval_ms = 1;
        let api = Api::new(config).unwrap();
        let parent: Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        )).unwrap();
        api.replica.install_baseline(parent.clone()).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let calls_route = calls.clone();
        let read_seen = Arc::new(tokio::sync::Notify::new());
        let read_seen_route = read_seen.clone();
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            get(move || async move {
                calls_route.fetch_add(1, Ordering::Relaxed);
                read_seen_route.notify_one();
                std::future::pending::<(StatusCode, Json<Value>)>().await
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let retry = {
            let api = api.clone();
            let reference = parent.reference.clone();
            tokio::spawn(async move {
                let state = api.child_sync("solana:localnet").unwrap();
                api.retry_retained_owner(
                    "solana:localnet",
                    state,
                    tokio::time::Instant::now() + Duration::from_secs(5),
                    &reference,
                ).await;
            })
        };
        read_seen.notified().await;
        let manual = {
            let api = api.clone();
            tokio::spawn(async move {
                api.sync_chain("solana:localnet", None).await;
            })
        };
        manual.await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        retry.abort();
        server.abort();
    }

    #[tokio::test]
    async fn retained_retry_republishes_hint_after_another_proof() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        config.config.journal.poll_interval_ms = 1_000;
        let api = Api::new(config).unwrap();
        let parent = quote_parent();
        let child = child_snapshot(&parent);
        let record = child_record(&child);
        let calls = Arc::new(AtomicU64::new(0));
        let calls_route = calls.clone();
        let parent_route = parent.clone();
        let child_route = child.clone();
        let record_route = record.clone();
        let routes = Router::new()
            .route("/internal/chains/solana:localnet/baseline", get(move || {
                let n = calls_route.fetch_add(1, Ordering::Relaxed);
                let parent = parent_route.clone();
                let child = child_route.clone();
                async move {
                    if n < 2 {
                        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                            "error":"CHAIN_NOT_READY",
                            "publication":{"kind":"BANK","publishedRef":parent.reference}
                        }))).into_response()
                    } else {
                        Json(child).into_response()
                    }
                }
            }))
            .route("/internal/chains/solana:localnet/journal", get(move || {
                std::future::ready(Json(vec![record_route.clone()]))
            }));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        assert!(matches!(api.sync_http(&chain).await, Some(HttpSyncOutcome::Retained(_))));
        let state = api.child_sync(&chain).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut retry = Box::pin(api.retry_retained_owner(&chain, state, deadline, &parent.reference));
        struct NoopWaker;
        impl std::task::Wake for NoopWaker {
            fn wake(self: Arc<Self>) {}
        }
        let waker = std::task::Waker::from(Arc::new(NoopWaker));
        let mut context = std::task::Context::from_waker(&waker);
        assert!(matches!(std::future::Future::poll(retry.as_mut(), &mut context), std::task::Poll::Pending));
        let _waiter = state.live_hints.hint_child(&parent.reference, Instant::now() + Duration::from_secs(2));
        retry.await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        tokio::time::timeout(Duration::from_secs(1), state.live_hints.wake.notified())
            .await
            .expect("retained retry should requeue the live hint");
        let mut cooldown = Instant::now() - Duration::from_secs(2);
        api.sync_child_hint(
            &chain,
            state,
            tokio::time::Instant::now() + Duration::from_secs(2),
            &mut cooldown,
        ).await;
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(api.replica.view(&chain).unwrap().reference, child.reference);
        server.abort();
    }

    #[tokio::test]
    async fn retained_retry_wait_helper_filters_hints_and_honors_wake() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls.truncate(1);
        let api = Api::new(config).unwrap();
        let parent = quote_parent();
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        let state = api.child_sync(&chain).unwrap();
        let wake = tokio::time::Instant::now() + Duration::from_secs(30);
        let deadline = wake + Duration::from_secs(30);
        let waiting = {
            let api = api.clone();
            let reference = parent.reference.clone();
            let wait_chain = chain.clone();
            tokio::spawn(async move {
                let state = api.child_sync(&wait_chain).unwrap();
                api.wait_retained_retry(&wait_chain, state, &reference, wake, deadline).await
            })
        };
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        let notified_waiter = state.live_hints.hint_child(
            &parent.reference,
            Instant::now() + Duration::from_secs(60),
        );
        assert!(tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("hint wake should be observed")
            .unwrap());
        drop(notified_waiter);

        let wake = tokio::time::Instant::now() + Duration::from_secs(30);
        let deadline = wake + Duration::from_secs(30);
        let valid_waiter = state.live_hints.hint_child(
            &parent.reference,
            Instant::now() + Duration::from_secs(60),
        );
        assert!(api.wait_retained_retry(&chain, state, &parent.reference, wake, deadline).await);
        drop(valid_waiter);

        let mut different = parent.reference.clone();
        different.block.hash.push('x');
        let invalid_waiter = state.live_hints.hint_child(
            &different,
            Instant::now() + Duration::from_secs(60),
        );
        let invalid_wake = tokio::time::Instant::now() + Duration::from_millis(20);
        let invalid_deadline = invalid_wake + Duration::from_secs(1);
        let invalid_wait = {
            let api = api.clone();
            let reference = parent.reference.clone();
            let wait_chain = chain.clone();
            tokio::spawn(async move {
                let state = api.child_sync(&wait_chain).unwrap();
                api.wait_retained_retry(&wait_chain, state, &reference, invalid_wake, invalid_deadline).await
            })
        };
        tokio::task::yield_now().await;
        assert!(!invalid_wait.is_finished());
        tokio::time::sleep_until(invalid_wake).await;
        assert!(invalid_wait.await.unwrap());
        drop(invalid_waiter);

        let expired = state.live_hints.hint_child(
            &parent.reference,
            Instant::now() - Duration::from_millis(1),
        );
        assert!(api.retained_hint(&chain, state, &parent.reference, deadline).is_none());
        drop(expired);

        let released = state.live_hints.hint_child(
            &parent.reference,
            Instant::now() + Duration::from_secs(60),
        );
        drop(released);
        let released_wake = tokio::time::Instant::now() + Duration::from_millis(20);
        let released_deadline = released_wake + Duration::from_secs(1);
        let released_wait = {
            let api = api.clone();
            let reference = parent.reference.clone();
            let wait_chain = chain.clone();
            tokio::spawn(async move {
                let state = api.child_sync(&wait_chain).unwrap();
                api.wait_retained_retry(&wait_chain, state, &reference, released_wake, released_deadline).await
            })
        };
        tokio::task::yield_now().await;
        assert!(!released_wait.is_finished());
        tokio::time::sleep_until(released_wake).await;
        assert!(released_wait.await.unwrap());
    }

    #[tokio::test]
    async fn strict_head_quote_uses_child_published_during_retained_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        config.config.journal.poll_interval_ms = 1_000;
        let api = Api::new(config).unwrap();
        let parent = quote_parent();
        let child = child_snapshot(&parent);
        let record = child_record(&child);
        let calls = Arc::new(AtomicU64::new(0));
        let calls_route = calls.clone();
        let parent_route = parent.clone();
        let child_route = child.clone();
        let record_route = record.clone();
        let routes = Router::new()
            .route("/internal/chains/solana:localnet/baseline", get(move || {
                let n = calls_route.fetch_add(1, Ordering::Relaxed);
                let parent = parent_route.clone();
                let child = child_route.clone();
                async move {
                    if n == 0 {
                        (StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                            "error":"CHAIN_NOT_READY",
                            "publication":{"kind":"BANK","publishedRef":parent.reference}
                        }))).into_response()
                    } else {
                        Json(child).into_response()
                    }
                }
            }))
            .route("/internal/chains/solana:localnet/journal", get(move || {
                std::future::ready(Json(vec![record_route.clone()]))
            }))
            .route("/internal/chains/solana:localnet/quote-head", get({
                let child = child.clone();
                move || {
                    let child = child.clone();
                    async move {
                        Json(json!({
                            "snapshotRef": child.reference,
                            "observedHead": child.reference.block,
                            "observedAtMs": now_ms()
                        }))
                    }
                }
            }));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let chain = parent.reference.block.chain_key.clone();
        api.replica.install_baseline(parent.clone()).unwrap();
        assert!(matches!(api.sync_http(&chain).await, Some(HttpSyncOutcome::Retained(_))));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let retry = {
            let api = api.clone();
            let retry_chain = chain.clone();
            let reference = parent.reference.clone();
            tokio::spawn(async move {
                let state = api.child_sync(&retry_chain).unwrap();
                api.retry_retained_owner(&retry_chain, state, deadline, &reference).await;
            })
        };
        let mut request_body = quote_request(&parent);
        request_body["statePolicy"] = json!({"consistency":"HEAD","maxAgeBlocks":1});
        let request = Request::post("/v1/quote")
            .header("authorization", format!("Bearer {}", api.config.token))
            .header("content-type", "application/json")
            .body(Body::from(request_body.to_string())).unwrap();
        let response = api.handler().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response_body = axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let response_json: Value = serde_json::from_slice(&response_body).unwrap();
        assert_eq!(response_json["snapshotRef"], json!(child.reference));
        retry.await.unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn strict_head_quote_leaves_time_for_follow_up_rpc() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source];
        config.config.api.quote_timeout_ms = 200;
        let api = Api::new(config).unwrap();
        // At the 200 ms caller budget the new HEAD formula yields 66 ms,
        // while the old half-budget formula yields 100 ms.
        assert_eq!(bank_wait_ms(Duration::from_millis(200), 200), 100);
        assert_eq!(owner_head_bank_wait_ms(Duration::from_millis(200), 200), 66);
        let child = child_snapshot(&quote_parent());
        let observed_wait = Arc::new(AtomicU64::new(0));
        let observed_wait_route = observed_wait.clone();
        let routes = Router::new().route("/internal/chains/solana:localnet/quote-head", get({
            let child = child.clone();
            move |headers: HeaderMap| {
                let child = child.clone();
                let observed_wait = observed_wait_route.clone();
                async move {
                    let wait_ms = headers
                        .get("x-xone-wait-bank-ms")
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(0);
                    observed_wait.store(wait_ms, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                    Json(json!({
                        "snapshotRef": child.reference,
                        "observedHead": child.reference.block,
                        "observedAtMs": now_ms()
                    })).into_response()
                }
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        api.replica.install_baseline(child.clone()).unwrap();
        let mut request_body = quote_request(&child);
        request_body["statePolicy"] = json!({"consistency":"HEAD","maxAgeBlocks":1});
        let request = Request::post("/v1/quote")
            .header("authorization", format!("Bearer {}", api.config.token))
            .header("content-type", "application/json")
            .body(Body::from(request_body.to_string())).unwrap();
        let response = api.handler().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response_body = axum::body::to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let response_json: Value = serde_json::from_slice(&response_body).unwrap();
        assert_eq!(response_json["snapshotRef"], json!(child.reference));
        assert_eq!(response_json["observedHead"], json!(child.reference.block));
        let wait_ms = observed_wait.load(Ordering::Relaxed);
        // Model the 110 ms follow-up RPC arithmetically so this test keeps
        // its budget proof without adding another scheduler-sensitive sleep.
        assert!(wait_ms > 0 && wait_ms <= 66, "wait_ms={wait_ms}");
        assert!(wait_ms + 110 < 200, "wait_ms={wait_ms}");
        server.abort();
    }

    #[tokio::test]
    async fn publication_ignored_for_evm_and_kafka() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        config.config.journal.source_urls = vec![source];
        let mut api = Api::new(config.clone()).unwrap();
        let evm = crate::evm_snapshot::snapshot(1);
        let solana: Snapshot = serde_json::from_str(include_str!(
            "../../../test/fixtures/solana/baseline.json"
        )).unwrap();
        api.replica.install_baseline(evm.clone()).unwrap();
        api.replica.install_baseline(solana.clone()).unwrap();
        let solana_reference = solana.reference.clone();
        let routes = Router::new().route(
            "/internal/chains/evm:31337/baseline",
            get(move || std::future::ready((StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                "error":"CHAIN_NOT_READY",
                "publication":{"kind":"BANK","publishedRef":evm.reference}
            }))).into_response())),
        ).route(
            "/internal/chains/solana:localnet/baseline",
            get(move || std::future::ready((StatusCode::SERVICE_UNAVAILABLE, Json(json!({
                "error":"CHAIN_NOT_READY",
                "publication":{"kind":"BANK","publishedRef":solana_reference}
            }))).into_response())),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        api.sync_http("evm:31337").await;
        assert!(api.replica.view("evm:31337").is_err());
        assert_http_not_ready_for_chain(&api, "evm:31337").await;
        Arc::make_mut(&mut api.config).config.journal.transport = "kafka".into();
        assert!(api.child_sync("solana:localnet").is_none());
        api.sync_chain("solana:localnet", None).await;
        assert!(api.replica.view("solana:localnet").is_err());
        assert_http_not_ready(&api).await;
        server.abort();
    }
}

#[cfg(test)]
#[path = "../tests/support/evm_snapshot.rs"]
mod evm_snapshot;

#[cfg(test)]
#[path = "../tests/support/fixture_policy.rs"]
mod fixture_policy;

#[cfg(test)]
mod rate_limit_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[test]
    fn retry_delay_rounds_up_to_the_next_minute() {
        for (now, seconds) in [
            (0, 60),
            (999, 60),
            (1_000, 59),
            (58_999, 2),
            (59_000, 1),
            (59_999, 1),
            (60_000, 60),
        ] {
            assert_eq!(quota_retry_after_secs(now), seconds);
        }
    }

    #[tokio::test]
    async fn receipt_journal_capacity_is_not_a_retryable_rate_limit() {
        let response = failure(err("RECEIPT_JOURNAL_LIMIT")).into_response();
        assert_eq!(response.status(), StatusCode::INSUFFICIENT_STORAGE);
        assert!(!response.headers().contains_key("retry-after"));
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"error":"RECEIPT_JOURNAL_LIMIT"})
        );
    }

    #[tokio::test]
    async fn simulation_and_submission_busy_preserve_error_codes() {
        for (code, error) in [
            ("SUBMISSION_BUSY", failure(err("SUBMISSION_BUSY"))),
            ("SBF_SIMULATION_BUSY", failure(err("SBF_SIMULATION_BUSY"))),
            (
                "SIMULATION_BUSY",
                simulation_failure(local_simulation::Failure::new("SIMULATION_BUSY", "worker")),
            ),
        ] {
            let response = error.into_response();
            assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
            assert_eq!(response.headers()["retry-after"], "1");
            let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["error"], code);
            if code == "SIMULATION_BUSY" {
                assert_eq!(body["phase"], "worker");
            }
        }
    }

    #[tokio::test]
    async fn invalid_funding_address_leaves_quote_caches_empty() {
        let (config, snapshot, mut body) = cache_gc::tests::direct_v2_fixture();
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        let fields = body.as_object_mut().unwrap();
        fields.remove("maxSellAmount");
        fields.remove("buyAmount");
        body["kind"] = json!("EXACT_IN");
        body["sellAmount"] = json!("1000");
        body["caller"] = json!("invalid");
        let error = api.quote(serde_json::from_value(body).unwrap()).await.unwrap_err();
        assert_eq!(error.0, "INVALID_REQUEST");
        assert!(api.cache.lock().unwrap().is_empty());
        assert!(api.exact_out_cache.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn quote_capacity_returns_short_retry_then_recovers() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.api.quote_concurrency = 1;
        config.token = "test-quote-capacity-credential".into();
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(address_baseline::baseline()).unwrap();
        let request = || {
            let body = json!({"chainKey":"evm:31337","kind":"EXACT_IN","sellToken":address_baseline::A,
                "buyToken":address_baseline::C,"sellAmount":"10003","slippageBps":50,"verification":"FAST"});
            Request::builder()
                .method("POST")
                .uri("/v1/quote")
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let permit = api.permits.clone().try_acquire_owned().unwrap();
        let busy = api.handler().oneshot(request()).await.unwrap();
        assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(busy.headers()["retry-after"], "1");
        let bytes = axum::body::to_bytes(busy.into_body(), 1024).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"error":"RATE_LIMITED"})
        );
        drop(permit);
        let ok = api.handler().oneshot(request()).await.unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        assert!(!ok.headers().contains_key("retry-after"));
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use crate::evm_snapshot::snapshot;
    use xone_kafka_transport::{KafkaProducer, Unit};

    #[test]
    fn kafka_block_refreshes_only_parlia_evidence_on_evm() {
        let parlia = |pin: &str| json!({
            "version": 1, "kind": "parlia-owner-evidence-v1", "original_source": "rpc",
            "trust_root": format!("0x{}", "c".repeat(64)),
            "archive_id": pin, "evidence_sha256": pin.repeat(64)
        }).to_string();
        for (chain, update, changes) in [
            ("evm:56", parlia("b"), true),
            ("evm:56", "different-label".into(), false),
            ("evm:31337", parlia("b"), false),
        ] {
            let replica = Replica::new(vec![(chain.into(), "chain-parser-go".into(), 1)]);
            let mut bank = snapshot(1);
            bank.reference.block.chain_key = chain.into();
            bank.pools[0].chain_key = chain.into();
            bank.source = if changes { parlia("a") } else { "rpc".into() };
            let expected = if changes { update.clone() } else { bank.source.clone() };
            replica.install_baseline(bank.clone()).unwrap();
            bank.reference.journal_seq += 1;
            bank.reference.block.number_or_slot += 1;
            bank.reference.block.parent_hash = bank.reference.block.hash.clone();
            bank.reference.block.hash = format!("0x{:064x}", 2);
            bank.source = update;
            bank.history_gaps.push(xone_domain::Gap { from: 5, to: 6, reason: "gap".into() });
            let mut block = Unit {
                kind: "BLOCK_COMMIT".into(),
                snapshot: bank,
                normalized_facts: None,
            };
            block.snapshot.history_gap_archive = Some(xone_domain::HistoryGapArchiveRef {
                through: 4, sha256: "f".repeat(64),
            });
            assert_eq!(
                apply_kafka_unit(&replica, chain, block.clone()).unwrap_err().0,
                "HISTORY_GAP_ARCHIVE_REQUIRES_BASELINE"
            );
            block.snapshot.history_gap_archive = None;
            apply_kafka_unit(&replica, chain, block).unwrap();
            let view = replica.view(chain).unwrap();
            assert!(view.history_gaps.is_empty());
            assert_eq!(view.source, expected);
        }
    }

    #[tokio::test]
    async fn suspended_http_recovery_pages_from_private_cursor_and_pins_growing_target() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![format!("{source}/offline"), source.clone()];
        let api = Api::new(config).unwrap();
        let timestamp = now_ms();
        let bank = move |seq| {
            let mut state = snapshot(seq);
            state.reference.online_generation = 1;
            state.reference.block.number_or_slot = 99 + seq;
            state.reference.block.timestamp_ms = timestamp;
            state
        };
        let initial = bank(1);
        let chain = &initial.reference.block.chain_key;
        let baseline = Arc::new(Mutex::new(bank(102)));
        let owner = baseline.clone();
        let reads = Arc::new(AtomicU64::new(0));
        let baseline_reads = reads.clone();
        let cursors = Arc::new(Mutex::new(Vec::new()));
        let requests = cursors.clone();
        let fault = Arc::new(AtomicU64::new(0));
        let corrupt_at = fault.clone();
        let limit = Arc::new(AtomicU64::new(101));
        let head = limit.clone();
        let routes = Router::new().route(
            &format!("/offline/internal/chains/{chain}/baseline"),
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        ).route(
            &format!("/internal/chains/{chain}/baseline"),
            get(move || {
                baseline_reads.fetch_add(1, Ordering::Relaxed);
                std::future::ready(Json(owner.lock().unwrap().clone()))
            }),
        ).route(
            &format!("/internal/chains/{chain}/journal"),
            get(move |uri: axum::http::Uri| {
                let after: u64 = uri.query().unwrap().strip_prefix("after=").unwrap().parse().unwrap();
                requests.lock().unwrap().push(after);
                let end = (after + 100).min(head.load(Ordering::Relaxed));
                let records: Vec<_> = (after + 1..=end).map(|seq| {
                    let mut state = bank(seq);
                    if seq == corrupt_at.load(Ordering::Relaxed) {
                        state.reference.block.hash = format!("0x{:064x}", 999);
                    }
                    Record {
                        reference: state.reference,
                        kind: "BLOCK_COMMIT".into(),
                        record_id: String::new(),
                        payload_hash: xone_domain::hash(&state.pools).unwrap(),
                        pools: state.pools,
                        normalized_facts: None,
                    }
                }).collect();
                std::future::ready(Json(records))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        api.replica.install_baseline(initial.clone()).unwrap();
        api.replica.suspend(chain);
        for (end, corrupt, error) in [
            (101, 0, "JOURNAL_INCOMPLETE_TAIL"),
            (102, 102, "SNAPSHOT_CONTENT_CONFLICT"),
        ] {
            limit.store(end, Ordering::Relaxed);
            fault.store(corrupt, Ordering::Relaxed);
            assert_eq!(api.sync_source(&source, chain, None).await.unwrap_err().0, error);
            assert_eq!(api.replica.last_reference(chain).unwrap().unwrap(), initial.reference);
            assert!(api.replica.view(chain).is_err());
            assert_eq!(std::mem::take(&mut *cursors.lock().unwrap()), [1, 101]);
        }
        fault.store(0, Ordering::Relaxed);
        // Only the middle target disagrees with the otherwise valid journal.
        // Neither its predecessor nor its successor may hide the conflict.
        for seq in [402, 403, 404] {
            let mut expected = bank(seq);
            if seq == 403 {
                expected.pools[0].reserve0 = initial.pools[0].reserve1.clone();
            }
            *baseline.lock().unwrap() = expected;
            limit.store(seq, Ordering::Relaxed);
            let error = api.sync_source(&source, chain, None).await.unwrap_err();
            assert_eq!(error.0, if seq == 404 { "SNAPSHOT_CONTENT_CONFLICT" } else { "JOURNAL_PAGE_PENDING" });
            assert!(api.replica.view(chain).is_err());
            assert_eq!(api.replica.last_reference(chain).unwrap().unwrap(), initial.reference);
        }
        assert_eq!(std::mem::take(&mut *cursors.lock().unwrap()), [1, 101, 201, 301, 401]);
        *baseline.lock().unwrap() = bank(102);
        limit.store(102, Ordering::Relaxed);
        api.sync_source(&source, chain, None).await.unwrap();
        assert_eq!(api.replica.view(chain).unwrap().reference, bank(102).reference);
        cursors.lock().unwrap().clear();
        api.replica.suspend(chain);
        for corrupt in [303, 0] {
            *baseline.lock().unwrap() = bank(303);
            limit.store(303, Ordering::Relaxed);
            api.sync_http(chain).await;
            assert_eq!(api.replica.last_reference(chain).unwrap().unwrap(), bank(102).reference);
            assert!(api.replica.view(chain).is_err());
            *baseline.lock().unwrap() = bank(304);
            limit.store(304, Ordering::Relaxed);
            fault.store(corrupt, Ordering::Relaxed);
            if corrupt != 0 {
                let result = api.sync_source(&source, chain, None).await;
                assert_eq!(result.unwrap_err().0, "SNAPSHOT_CONTENT_CONFLICT");
                assert!(api.replica.view(chain).is_err());
            } else {
                api.sync_http(chain).await;
                assert_eq!(api.replica.view(chain).unwrap().reference, bank(304).reference);
            }
            assert_eq!(std::mem::take(&mut *cursors.lock().unwrap()), [102, 202, 302]);
        }
        // Far behind a moving tip, pause baseline probes without pausing
        // journal progress. Refresh before publishing the caught-up head.
        api.replica.suspend(chain);
        reads.store(0, Ordering::Relaxed);
        for seq in 1505..=1511 {
            *baseline.lock().unwrap() = bank(seq);
            limit.store(seq, Ordering::Relaxed);
            api.sync_http(chain).await;
            if seq < 1511 {
                assert!(api.replica.view(chain).is_err());
            }
        }
        assert_eq!(reads.load(Ordering::Relaxed), 6);
        assert_eq!(api.replica.view(chain).unwrap().reference, bank(1511).reference);
        server.abort();
    }

    #[tokio::test]
    async fn suspended_http_recovery_requires_the_complete_matching_journal_and_applies_tail() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source.clone()];
        let api = Api::new(config).unwrap();
        let initial = snapshot(1);
        let chain = &initial.reference.block.chain_key;
        let child = |seq| {
            let mut bank = snapshot(seq);
            bank.reference.online_generation = initial.reference.online_generation;
            bank.reference.block.number_or_slot = initial.reference.block.number_or_slot + seq - 1;
            bank
        };
        let commit = |bank: Snapshot| Record {
            reference: bank.reference,
            kind: "BLOCK_COMMIT".into(),
            record_id: String::new(),
            payload_hash: xone_domain::hash(&bank.pools).unwrap(),
            pools: bank.pools,
            normalized_facts: None,
        };
        let first = commit(child(2));
        let checkpoint = child(3);
        let target = commit(checkpoint.clone());
        let tail = commit(child(4));
        let mut wrong_ref = target.clone();
        wrong_ref.reference.block.hash = format!("0x{:064x}", 99);
        let mut wrong_pool = checkpoint.clone();
        wrong_pool.pools[0].reserve0 = target.pools[0].reserve1.clone();
        let wrong_pool = commit(wrong_pool);
        let journal = Arc::new(std::sync::Mutex::new(Vec::<Record>::new()));
        let response = journal.clone();
        let online = Arc::new(AtomicBool::new(false));
        let routes = Router::new().route(
            &format!("/internal/chains/{chain}/baseline"),
            get(move || {
                let body = if online.swap(true, Ordering::Relaxed) {
                    Json(checkpoint.clone()).into_response()
                } else {
                    StatusCode::SERVICE_UNAVAILABLE.into_response()
                };
                std::future::ready(body)
            }),
        ).route(
            &format!("/internal/chains/{chain}/journal"),
            get(move || std::future::ready(Json(response.lock().unwrap().clone()))),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        api.replica.install_baseline(initial.clone()).unwrap();
        let old = api.replica.view(chain).unwrap();
        api.sync_http(chain).await;
        assert!(!old.is_valid());
        for (batch, error) in [
            (vec![first.clone(), wrong_ref.clone()], "SNAPSHOT_CONTENT_CONFLICT"),
            (vec![first.clone(), wrong_pool], "SNAPSHOT_CONTENT_CONFLICT"),
            (vec![first.clone(), target.clone(), wrong_ref], "SNAPSHOT_CONTENT_CONFLICT"),
            (vec![first.clone()], "JOURNAL_INCOMPLETE_TAIL"),
            (vec![first.clone(), tail.clone()], "JOURNAL_INCOMPLETE_TAIL"),
            (vec![target.clone()], "JOURNAL_SEQUENCE_GAP"),
        ] {
            *journal.lock().unwrap() = batch;
            for _ in 0..2 {
                assert_eq!(api.sync_source(&source, chain, None).await.unwrap_err().0, error);
                assert!(api.replica.view(chain).is_err());
                assert_eq!(api.replica.last_reference(chain).unwrap().unwrap(), initial.reference);
            }
        }
        *journal.lock().unwrap() = vec![first.clone(), first, target.clone(), target, tail.clone()];
        api.sync_source(&source, chain, None).await.unwrap();
        assert_eq!(api.replica.view(chain).unwrap().reference, tail.reference);
        assert!(!old.is_valid());
        server.abort();
    }

    #[tokio::test]
    async fn baseline_retry_child_tick_cancels_optional_read_but_real_503_suspends() {
        let chain = "solana:localnet";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
        config.config.journal.request_timeout_ms = 2_000;
        let api = Api::new(config).unwrap();
        let bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json")
        ).unwrap();
        api.replica.install_baseline(bank.clone()).unwrap();
        let original = Arc::downgrade(&api.replica.view(chain).unwrap());
        let calls = Arc::new(AtomicU64::new(0));
        let (send, mut waits) = tokio::sync::mpsc::unbounded_channel();
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            axum::routing::get({
                let calls = calls.clone();
                let bank = bank.clone();
                move |headers: HeaderMap| {
                    let index = calls.fetch_add(1, Ordering::Relaxed);
                    let bank = bank.clone();
                    send.send(headers.get("x-xone-wait-bank-ms").cloned()).unwrap();
                    async move {
                        match index {
                            0 => std::future::pending().await,
                            1 => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                            _ => Json(bank).into_response(),
                        }
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let state = api.child_sync(chain).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        let waiter = state.live_hints.hint_child(&bank.reference, until);
        let mut cooldown = Instant::now();
        let tick = tokio::time::Instant::now() + Duration::from_millis(150);
        api.sync_child_hint(chain, state, tick, &mut cooldown).await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(waits.try_recv().unwrap().is_none());
        assert!(state.lock.lock().await.upgrade().is_none());
        assert!(original.ptr_eq(&Arc::downgrade(&api.replica.view(chain).unwrap())));
        assert!(state.active_retry().is_none());
        tokio::time::sleep_until(cooldown.into()).await;
        api.sync_child_hint(chain, state, until.into(), &mut cooldown).await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(waits.try_recv().unwrap().is_none());
        assert_eq!(api.replica.view(chain).err().unwrap().0, "CHAIN_NOT_READY");
        assert!(state.active_retry().is_none());
        drop(waiter);
        api.sync_chain(chain, Some(tokio::time::Instant::now() + Duration::from_secs(2))).await;
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(waits.try_recv().unwrap().unwrap(), "100");
        let restored = api.replica.view(chain).unwrap();
        assert_eq!(restored.reference, bank.reference);
        assert!(!original.ptr_eq(&Arc::downgrade(&restored)));
        assert!(state.lock.lock().await.upgrade().is_none());
        server.abort();
    }

    #[tokio::test]
    async fn baseline_retry_child_hints_coalesce_and_only_wake_for_a_live_parent() {
        let chain = "solana:localnet";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source.clone()];
        let mut api = Api::new(config).unwrap();
        let bank: Snapshot = serde_json::from_str(
            include_str!("../../../test/fixtures/solana/baseline.json")
        ).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let routes = Router::new().route(
            "/internal/chains/solana:localnet/baseline",
            axum::routing::get({
                let calls = calls.clone();
                let bank = bank.clone();
                move || {
                    calls.fetch_add(1, Ordering::Relaxed);
                    std::future::ready(axum::Json(bank.clone()))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        assert!(api.child_sync("evm:1").is_none());
        api.replica.install_baseline(bank.clone()).unwrap();
        let state = api.child_sync(chain).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        let mut cooldown = Instant::now();
        let mut earlier = bank.reference.clone();
        earlier.block.number_or_slot -= 1;
        let past = Instant::now();
        for (parent, expires, cancel) in [
            (&earlier, until, false), (&bank.reference, past, false), (&bank.reference, until, true)
        ] {
            let mut waiter = Some(state.live_hints.hint_child(parent, expires));
            if cancel {
                waiter.take();
            }
            api.sync_child_hint(chain, state, until.into(), &mut cooldown).await;
            drop(waiter);
            assert_eq!(calls.load(Ordering::Relaxed), 0);
        }
        let first = state.live_hints.hint_child(&bank.reference, until);
        let second = state.live_hints.hint_child(&bank.reference, until);
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        state.live_hints.wake.notified().await;
        api.sync_child_hint(chain, state, until.into(), &mut cooldown).await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(cooldown > Instant::now());
        api.sync_child_hint(chain, state, until.into(), &mut cooldown).await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        api.replica.suspend(chain);
        cooldown = Instant::now();
        api.sync_child_hint(chain, state, until.into(), &mut cooldown).await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        drop(second);
        Arc::make_mut(&mut api.config).config.journal.source_urls.push(source);
        assert!(api.child_sync(chain).is_none());
        let journal = &mut Arc::make_mut(&mut api.config).config.journal;
        journal.source_urls.pop();
        journal.transport = "kafka".into();
        assert!(api.child_sync(chain).is_none());
        server.abort();
    }

    #[tokio::test]
    async fn baseline_retry_jitter_leaves_room_for_the_regular_tick() {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let mut api = Api::new(config).unwrap();
        for ms in [1, 10, 200, 60_000] {
            Arc::make_mut(&mut api.config).config.journal.poll_interval_ms = ms;
            let interval = Duration::from_millis(ms);
            let first = api.recovery_delays("evm:1", 0).0;
            let last = api.recovery_delays("evm:1", u8::MAX).0;
            assert!(first > Duration::ZERO && first < last);
            assert!(last <= interval / 2 && last <= Duration::from_millis(100));
        }
    }

    #[tokio::test]
    async fn baseline_retry_jitter_reserves_head_time_only_for_single_http_solana() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec!["http://127.0.0.1:8080".into()];
        let mut api = Api::new(config).unwrap();
        let chain = "solana:localnet";
        for (key, transport, count, interval, timeout, low_us) in [
            (chain, "http-development", 1, 200, 200, 12_500),
            (chain, "http-development", 1, 200, 80, 5_000),
            (chain, "http-development", 1, 20, 200, 5_000),
            (chain, "http-development", 1, 1_000, 1_500, 50_000),
            ("evm:1", "http-development", 1, 200, 200, 50_000),
            (chain, "http-development", 2, 200, 200, 50_000),
            (chain, "kafka", 1, 200, 200, 50_000),
        ] {
            let cfg = &mut Arc::make_mut(&mut api.config).config;
            cfg.api.quote_timeout_ms = timeout;
            cfg.journal.poll_interval_ms = interval;
            cfg.journal.transport = transport.into();
            cfg.journal.source_urls.resize(count, "http://127.0.0.1:8081".into());
            let low = Duration::from_micros(low_us);
            let normal = (Duration::from_millis(interval) / 4).min(Duration::from_millis(50));
            assert_eq!(api.recovery_delays(key, 0), (normal, low));
            assert_eq!(api.recovery_delays(key, u8::MAX), (normal * 2, low * 2));
            let middle = api.recovery_delays(key, 128).1;
            assert!(low < middle && middle < low * 2);
        }
    }

    #[tokio::test]
    async fn bank_wait_is_limited_to_suspended_solana_retry_and_single_owner_head() {
        assert_eq!(bank_wait_ms(Duration::from_micros(1999), 2000), 0);
        assert_eq!(bank_wait_ms(Duration::from_millis(49), 2000), 24);
        assert_eq!(bank_wait_ms(Duration::from_secs(1), 65), 32);
        assert_eq!(bank_wait_ms(Duration::from_secs(1), 2000), 100);

        for (remaining_ms, expected) in [
            (200, 66), (198, 66), (180, 60), (150, 50), (100, 33),
            (50, 16), (49, 16), (3, 1), (2, 1),
        ] {
            assert_eq!(owner_head_bank_wait_ms(Duration::from_millis(remaining_ms), 2_000), expected);
        }
        assert_eq!(owner_head_bank_wait_ms(Duration::from_micros(1_999), 2_000), 0);
        assert_eq!(owner_head_bank_wait_ms(Duration::from_secs(2), 2_000), 100);
        assert_eq!(owner_head_bank_wait_ms(Duration::from_millis(200), 80), 26);
        let mut previous = 0;
        for remaining_ms in 0..=2_000 {
            let wait = owner_head_bank_wait_ms(Duration::from_millis(remaining_ms), 2_000);
            assert!(wait >= previous && wait <= bank_wait_ms(Duration::from_millis(remaining_ms), 2_000));
            if bank_wait_ms(Duration::from_millis(remaining_ms), 2_000) > 0 {
                assert!(wait > 0);
            }
            previous = wait;
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source.clone()];
        let mut api = Api::new(config).unwrap();
        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let routes = Router::new().fallback(move |headers: HeaderMap| {
            let wait = headers.get("x-xone-wait-bank-ms")
                .map(|v| v.to_str().unwrap().parse::<u64>().unwrap());
            send.send(wait).unwrap();
            async { StatusCode::SERVICE_UNAVAILABLE }
        });
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let chain = "solana:localnet";
        api.sync_chain(chain, None).await;
        assert_eq!(received.try_recv().unwrap(), None);
        api.retry_suspended_owner(
            chain, &api.chain_sync[chain], tokio::time::Instant::now() + Duration::from_secs(2),
        ).await;
        assert_eq!(received.try_recv().unwrap(), Some(100));
        let head = format!("{source}/internal/chains/{chain}/quote-head");
        let deadline = || Instant::now() + Duration::from_secs(2);
        for (endpoint, path, expected) in [
            (StateEndpoint::OwnerHead(&source, deadline()), head.clone(), Some(100)),
            (StateEndpoint::OwnerHead(&source, Instant::now()), head.clone(), None),
            (StateEndpoint::OwnerHead(&source, deadline()), head.replace(chain, "evm:1"), None),
            (StateEndpoint::Owner(&source), head.replace("quote-head", "journal"), None),
        ] {
            let error = api.fetch_raw_limited(endpoint, &path, 4096).await.unwrap_err();
            assert_eq!(error.0, "STATE_SOURCE_STATUS");
            assert_eq!(received.try_recv().unwrap(), expected);
        }

        let head_deadline = Instant::now() + Duration::from_millis(200);
        let error = api.fetch_raw_limited(StateEndpoint::OwnerHead(&source, head_deadline), &head, 4096).await.unwrap_err();
        assert_eq!(error.0, "STATE_SOURCE_STATUS");
        let head_wait = received.try_recv().unwrap().expect("strict HEAD wait header");
        assert!(head_wait > 0 && head_wait <= 66);
        for (transport, count, expected) in [
            ("http-development", 2, None), ("kafka", 2, None), ("kafka", 1, Some(100)),
        ] {
            let journal = &mut Arc::make_mut(&mut api.config).config.journal;
            journal.source_urls = vec![source.clone(); count];
            journal.transport = transport.into();
            let endpoint = StateEndpoint::OwnerHead(&source, deadline());
            api.fetch_raw_limited(endpoint, &head, 4096).await.unwrap_err();
            assert_eq!(received.try_recv().unwrap(), expected);
            let error = api.sync_source(&source, chain, Some(deadline())).await.unwrap_err();
            assert_eq!(error.0, "OWNER_BASELINE_503");
            assert_eq!(received.try_recv().unwrap(), None);
        }
        assert!(received.try_recv().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn baseline_retry_excludes_journal_503_manual_sync_and_missed_ticks() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.source_urls = vec![source.clone()];
        let api = Api::new(config).unwrap();
        let first = snapshot(1);
        let chain = &first.reference.block.chain_key;
        let mut next = snapshot(2);
        next.reference.online_generation = first.reference.online_generation;
        let calls = Arc::new(AtomicU64::new(0));
        let counter = calls.clone();
        let routes = Router::new().route(
            &format!("/internal/chains/{chain}/baseline"),
            get(move || {
                let body = next.clone();
                let index = counter.fetch_add(1, Ordering::Relaxed);
                async move {
                    if index == 0 {
                        Json(body).into_response()
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    }
                }
            }),
        ).route(
            &format!("/internal/chains/{chain}/journal"),
            get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        api.replica.install_baseline(first.clone()).unwrap();
        assert_eq!(api.sync_source(&source, chain, None).await.unwrap_err().0, "STATE_SOURCE_STATUS");
        assert!(api.replica.view(chain).is_ok());

        api.sync_chain(chain, None).await;
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert!(api.replica.view(chain).is_err());
        api.replica.restore_owner_checkpoint(first.clone()).unwrap();
        api.sync_chain(chain, Some(tokio::time::Instant::now())).await;
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert!(api.replica.view(chain).is_err());
        server.abort();
    }

    #[tokio::test]
    async fn quote_view_policy_survives_recovery_and_fences_other_engines_and_budgets() {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let api = Api::new(config.clone()).unwrap();
        let initial = snapshot(1);
        let chain = &initial.reference.block.chain_key;
        api.replica.install_baseline(initial.clone()).unwrap();
        let view = api.replica.view(chain).unwrap();
        let policy = view.policy().unwrap();
        assert_eq!(policy.exact_in_engine, EXACT_IN_ENGINE);
        assert_eq!(policy.exact_out_engine, xone_execution_plan::exact_out::ENGINE);
        assert_eq!(policy.economic_policy_hash, config.economic_hash);
        assert_eq!(policy.search_policy_hash, api.search_policy_hash().unwrap());
        assert_eq!(view.view_id, hash(&initial.reference).unwrap());

        let owners = vec![(chain.clone(), "chain-parser-go".to_string(), 1)];
        for change in ["same", "in", "out", "economic", "search", "unbound"] {
            let mut policy = quote_policy(&config).unwrap();
            let altered = Arc::get_mut(&mut policy).unwrap();
            match change {
                "in" => altered.exact_in_engine = "other/1",
                "out" => altered.exact_out_engine = "other/2",
                "economic" => altered.economic_policy_hash = hash(&change).unwrap(),
                "search" => altered.search_policy_hash = hash(&change).unwrap(),
                _ => {}
            }
            let replica = if change == "unbound" {
                Replica::new(owners.clone())
            } else {
                Replica::with_quote_policy(owners.clone(), Default::default(), policy)
            };
            replica.restore_owner_checkpoint(initial.clone()).unwrap();
            let recovered = replica.view(chain).unwrap();
            assert_eq!(recovered.view_id, view.view_id);
            if change == "same" {
                api.check_view(&recovered).unwrap();
            } else {
                assert_eq!(api.check_view(&recovered).unwrap_err().0, "QUOTE_VIEW_POLICY_MISMATCH");
                let mut switched = api.clone();
                switched.replica = Arc::new(replica);
                assert_eq!(switched.check_view(&view).unwrap_err().0, "QUOTE_VIEW_POLICY_MISMATCH");
            }
        }
        let mut changed = api.clone();
        Arc::make_mut(&mut changed.config).config.api.quote_timeout_ms += 1;
        assert_eq!(changed.search_policy_hash().unwrap_err().0, "QUOTE_VIEW_POLICY_MISMATCH");
    }

    #[tokio::test]
    async fn quote_survives_a_continuous_writer_handoff_but_not_a_checkpoint_jump() {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let api = Api::new(config).unwrap();
        let initial = snapshot(1);
        let chain = &initial.reference.block.chain_key;
        let mut next = snapshot(2);
        next.reference.block.number_or_slot = initial.reference.block.number_or_slot + 1;
        next.reference.online_generation = initial.reference.online_generation;
        next.reference.writer_epoch += 1;
        api.replica.install_baseline(initial.clone()).unwrap();
        api.record_baseline(&initial.reference, "PEER_CHECKPOINT_AND_KAFKA", now_ms() - 5000, 173);
        let old = api.replica.view(chain).unwrap();
        api.replica
            .apply(xone_domain::Record {
                reference: next.reference.clone(),
                kind: "BLOCK_COMMIT".into(),
                normalized_facts: None,
                record_id: "writer-handoff".into(),
                payload_hash: xone_domain::hash(&next.pools).unwrap(),
                pools: next.pools.clone(),
            })
            .unwrap();
        api.check_view(&old).unwrap();
        let current = api.replica.view(chain).unwrap();
        assert_ne!(current.view_id, old.view_id);
        assert_eq!(current.policy(), old.policy());
        assert_eq!(old.reference, initial.reference);
        let report = api.recovery_status(chain, Some(&current));
        assert_eq!(report["baseline_source"], "PEER_CHECKPOINT_AND_KAFKA");
        assert_eq!(report["bounded_tail_bytes"], 173);
        assert!(report["baseline_age_ms"].as_u64().unwrap() >= 5000);
        assert!(api.recovery_prometheus().contains(&format!("xone_bounded_tail_bytes{{chain={chain:?}}} 173\n")));

        // An independently loaded checkpoint has the same metadata but no
        // journal continuity from this request's view.
        let other = Api::new(api.config.as_ref().clone()).unwrap();
        other.replica.restore_owner_checkpoint(next.clone()).unwrap();
        assert_eq!(other.check_view(&old).unwrap_err().0, "SNAPSHOT_REORGED");
        api.check_view(&current).unwrap();
        next.reference.journal_seq += 1;
        next.reference.writer_epoch += 1;
        next.reference.block.number_or_slot += 1;
        next.reference.block.parent_hash = next.reference.block.hash;
        next.reference.block.hash = format!("0x{:064x}", 3);
        api.replica.restore_owner_checkpoint(next).unwrap();
        for view in [&old, &current] {
            assert_eq!(api.check_view(view).unwrap_err().0, "SNAPSHOT_REORGED");
            assert!(api.recovery_status(chain, Some(view)).get("baseline_source").is_none());
        }
    }

    #[tokio::test]
    async fn per_chain_age_caps_recovery_and_quote_readiness_independently() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let first = &mut config.config.chains[0];
        first.max_state_age_ms = Some(10_000);
        let mut other = first.clone();
        other.key = "evm:31338".into();
        other.max_state_age_ms = None;
        config.config.chains.push(other);
        let api = Api::new(config).unwrap();
        let now = now_ms();
        assert!(api.baseline_is_fresh("evm:31337", now - 10_000, now));
        assert!(!api.baseline_is_fresh("evm:31337", now - 10_001, now));
        assert!(!api.baseline_is_fresh("evm:31338", now + 30_001, now));

        for (chain, ready) in [("evm:31337", false), ("evm:31338", true)] {
            let mut baseline = snapshot(1);
            baseline.reference.block.chain_key = chain.into();
            baseline.reference.block.timestamp_ms = now - 60_000;
            baseline.pools[0].chain_key = chain.into();
            baseline.reference.scope_hash = xone_domain::scope_hash(&baseline.pools).unwrap();
            assert_eq!(
                api.baseline_is_fresh(chain, baseline.reference.block.timestamp_ms, now),
                ready
            );
            // A previously installed view may age out while still held by a quote.
            api.replica.install_baseline(baseline).unwrap();
            let view = api.replica.view(chain).unwrap();
            let status = chain_status(State(api.clone()), HeaderMap::new(), Path(chain.into()))
                .await
                .unwrap();
            assert_eq!(status.0["ready"], ready);
            if ready {
                api.check_view(&view).unwrap();
            } else {
                assert_eq!(api.check_view(&view).unwrap_err().0, "STATE_TOO_OLD");
            }
        }
    }

    #[test]
    fn buffered_kafka_frames_drain_through_revocation_without_publishing_partial_units() {
        use std::collections::VecDeque;
        use xone_kafka_transport::{encode, Assembler};
        let mut snapshot = snapshot(1);
        let mut frames = VecDeque::new();
        for kind in ["BLOCK_COMMIT", "BLOCK_COMMIT", "ONLINE_SCOPE_REVOKED"] {
            snapshot.reference.journal_seq += 1;
            frames.extend(
                encode(
                    &Unit {
                        kind: kind.into(),
                        snapshot: snapshot.clone(),
                        normalized_facts: None,
                    },
                    1024,
                )
                .unwrap(),
            );
        }
        let total = frames.len();
        let mut consumed = 0;
        let mut assembler = Assembler::new(8 << 20);
        let units = drain_kafka_units(total + 1, || {
            let frame = frames.pop_front();
            let progressed = frame.is_some();
            let unit = if let Some(frame) = frame {
                consumed += 1;
                assembler.push(frame)?
            } else {
                None
            };
            Ok(KafkaPollStep {
                unit,
                cursor: Cursor {
                    topic: "test.frames".into(),
                    partition: 0,
                    offset: consumed as i64,
                },
                progressed,
            })
        })
        .unwrap();
        assert_eq!(units.len(), 3, "BEGIN/CHUNK are progress, not queue idle");
        assert_eq!(units.last().unwrap().0.kind, "ONLINE_SCOPE_REVOKED");
        assert_eq!(units.last().unwrap().1.offset, total as i64);
        let mut first = encode(
            &Unit {
                kind: "ONLINE_SCOPE_REVOKED".into(),
                snapshot,
                normalized_facts: None,
            },
            1024,
        )
        .unwrap()
        .into_iter();
        let mut assembler = Assembler::new(8 << 20);
        let mut offset = 0;
        let partial = drain_kafka_units(1, || {
            offset += 1;
            Ok(KafkaPollStep {
                unit: assembler.push(first.next().unwrap())?,
                cursor: Cursor {
                    topic: "test.frames".into(),
                    partition: 0,
                    offset,
                },
                progressed: true,
            })
        })
        .unwrap();
        assert!(
            partial.is_empty(),
            "incomplete unit must not become an applied cursor"
        );
        assert!(assembler.in_progress());
    }

    #[tokio::test]
    async fn kafka_poll_failure_between_barrier_and_commit_resumes_exact_applied_cursor() {
        let Ok(broker) = std::env::var("XONE_TEST_KAFKA_BROKER") else {
            return;
        };
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.journal.kafka.brokers = vec![broker.clone()];
        config
            .config
            .journal
            .kafka
            .topics
            .insert("evm:31337".into(), "test.router-reorg".into());
        config.config.journal.kafka.topics.insert(
            "solana:localnet".into(),
            "canonical.solana-localnet.v1".into(),
        );
        config.config.journal.source_urls.clear();
        config.config.journal.transport = "kafka".into();
        let api = Api::new(config).unwrap();
        let mut s = snapshot(1);
        let mut producer = KafkaProducer::open(
            std::slice::from_ref(&broker),
            "test.router-reorg",
            "test.router-reorg-writer",
            1024,
            8 << 20,
            Duration::from_secs(5),
        )
        .unwrap();
        let mut publish = |kind: &str, snapshot: &Snapshot| {
            producer
                .publish(
                    &Unit {
                        normalized_facts: None,
                        kind: kind.into(),
                        snapshot: snapshot.clone(),
                    },
                    || Ok(()),
                )
                .unwrap()
        };
        let cursor = publish("ONLINE_BASELINE_COMMIT", &s);
        let recovery = || {
            let view = api.replica.view("evm:31337").ok();
            api.recovery_status("evm:31337", view.as_deref())
        };
        // Start without a pinned UUID. Cold recovery must attest this exact
        // snapshot before a disconnected reader may resume its applied cursor.
        assert_eq!(api.kafka_topic_id("evm:31337").unwrap(), None);
        api.restore_kafka_checkpoint(
            "evm:31337",
            Bootstrap {
                cursor: cursor.clone(),
                snapshot: s.clone(),
            },
            "OWNER_CHECKPOINT_AND_KAFKA",
        )
        .await
        .unwrap();
        let kafka = &api.config.config.journal.kafka;
        let topic_id = xone_kafka_transport::consumer_topic_id(
            &kafka.connection(&api.config.root).unwrap(),
            &cursor.topic,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(api.kafka_topic_id("evm:31337").unwrap(), topic_id);
        assert_eq!(
            api.applied_cursors.lock().unwrap().get("evm:31337"),
            Some(&(s.reference.clone(), cursor)),
        );
        let old = api.replica.view("evm:31337").unwrap();
        assert_eq!(old.reference, s.reference);
        assert_eq!(
            api.readers.lock().unwrap().remove("evm:31337").unwrap().topic_id(),
            topic_id.as_deref(),
        );
        api.replica.suspend("evm:31337");
        api.sync_kafka("evm:31337").await;
        assert_eq!(
            api.replica.view("evm:31337").unwrap().reference,
            s.reference
        );
        assert!(!old.is_valid());

        let old = api.replica.view("evm:31337").unwrap();
        assert_eq!(recovery()["baseline_source"], "APPLIED_CHECKPOINT_AND_KAFKA");
        assert_eq!(recovery()["bounded_tail_bytes"], 0);
        api.replica.suspend("evm:31337");
        api.readers.lock().unwrap().remove("evm:31337");
        s.reference.journal_seq += 1;
        s.reference.block.number_or_slot += 1;
        s.reference.block.parent_hash = s.reference.block.hash;
        s.reference.block.hash = format!("0x{:064x}", s.reference.block.number_or_slot);
        publish("BLOCK_COMMIT", &s);
        api.sync_kafka("evm:31337").await;
        let unit = Unit {
            normalized_facts: None,
            kind: "BLOCK_COMMIT".into(),
            snapshot: s.clone(),
        };
        let bytes: usize = xone_kafka_transport::encode(&unit, 1024).unwrap()
            .iter().map(|frame| xone_kafka_transport::encode_frame(frame).unwrap().len()).sum();
        assert_eq!(recovery()["bounded_tail_bytes"], bytes);
        assert_eq!(
            api.replica.view("evm:31337").unwrap().reference,
            s.reference
        );
        assert!(!old.is_valid());

        let old = api.replica.view("evm:31337").unwrap();
        s.reference.journal_seq += 1;
        s.reference.canonical_epoch += 1;
        publish("REORG_BEGIN", &s);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while api.replica.last_reference("evm:31337").unwrap().as_ref() != Some(&s.reference)
            && tokio::time::Instant::now() < deadline
        {
            api.sync_kafka("evm:31337").await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!old.is_valid());
        let applied = api
            .applied_cursors
            .lock()
            .unwrap()
            .get("evm:31337")
            .unwrap()
            .0
            .clone();
        assert_eq!(applied, s.reference);
        assert!(recovery().get("baseline_source").is_none());
        // The same reset used after poll/check_lag failure. No checkpoint or
        // generation allocation is allowed to clear the pending barrier.
        api.replica.suspend("evm:31337");
        api.readers.lock().unwrap().remove("evm:31337");
        s.reference.journal_seq += 1;
        s.reference.block.hash =
            "0x3333333333333333333333333333333333333333333333333333333333333333".into();
        publish("REORG_COMMIT", &s);
        assert!(api.replica.restore_owner_checkpoint(s.clone()).is_err());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while api.replica.view("evm:31337").is_err() && tokio::time::Instant::now() < deadline {
            api.sync_kafka("evm:31337").await;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            api.replica.view("evm:31337").unwrap().reference,
            s.reference
        );
        assert!(!old.is_valid());

        let old = api.replica.view("evm:31337").unwrap();
        assert_eq!(recovery()["baseline_source"], "KAFKA_REORG_COMMIT");
        assert_eq!(recovery()["bounded_tail_bytes"], 0);
        api.replica.suspend("evm:31337");
        api.readers.lock().unwrap().remove("evm:31337");
        s.reference.journal_seq += 3;
        s.reference.online_generation += 1;
        s.reference.writer_epoch += 1;
        let new_cursor = publish("ONLINE_BASELINE_COMMIT", &s);
        api.sync_kafka("evm:31337").await;
        assert_eq!(recovery()["baseline_source"], "KAFKA_BASELINE");
        assert_eq!(recovery()["bounded_tail_bytes"], 0);
        assert_eq!(api.replica.view("evm:31337").unwrap().reference, s.reference);
        assert_eq!(
            api.applied_cursors.lock().unwrap().get("evm:31337"),
            Some(&(s.reference.clone(), new_cursor)),
        );
        assert!(!old.is_valid());
    }
}

#[cfg(test)]
mod source_auth_tests {
    use super::*;

    #[test]
    fn state_scope_matches_normalized_origin_and_path_boundary() {
        let base = "https://parser.example:443/owner";
        assert!(state_url_in_scope(
            "https://parser.example/owner/internal/chains/solana:localnet/execution-bank?slot=5",
            base,
        ));
        for outside in [
            "http://parser.example/owner/internal/test",
            "https://parser.example:444/owner/internal/test",
            "https://parser.example.attacker.invalid/owner/internal/test",
            "https://parser.example/owner-other/internal/test",
            "https://parser.example/owner/../peer/internal/test",
        ] {
            assert!(!state_url_in_scope(outside, base), "{outside}");
        }
    }
    #[tokio::test]
    async fn upstream_auth_is_independent_of_inbound_api_auth() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let routes = Router::new().route(
                "/a/internal/test",
                get(|headers: HeaderMap| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        == Some("Bearer upstream-only-token-1234567890")
                    {
                        (StatusCode::OK, "source-ok")
                    } else {
                        (StatusCode::UNAUTHORIZED, "missing upstream token")
                    }
                }),
            );
            axum::serve(listener, routes).await.unwrap();
        });
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        assert!(config.token.is_empty());
        config.config.journal.source_urls = vec![format!("{source}/a")];
        config.config.journal.source_auth_tokens.insert(
            format!("{source}/a"),
            "upstream-only-token-1234567890".into(),
        );
        config.config.journal.source_auth_tokens.insert(
            format!("{source}/////"),
            "other-upstream-root-token-123456".into(),
        );
        let api = Api::new(config).unwrap();
        let result = api
            .fetch_raw(&format!("{source}/a"), &format!("{source}/a/internal/test"))
            .await;
        server.abort();
        assert_eq!(result.unwrap(), b"source-ok");
    }
}
