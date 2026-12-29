//! One observation per authenticated HTTP request across all quote routes.
use super::*;
use std::{fmt::Write, future::Future, sync::OnceLock};
use xone_execution_preparation::rpc_meter;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Fast,
    Verified,
    Invalid,
}

impl Mode {
    fn parse(value: &str) -> Self {
        match value {
            "FAST" => Self::Fast,
            "VERIFIED" => Self::Verified,
            _ => Self::Invalid,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Success,
    Invalid,
    Denied,
    RateLimited,
    Busy,
    State,
    NoRoute,
    Deadline,
    Verification,
    Failed,
    Cancelled,
}

const OUTCOMES: [&str; 11] = [
    "success",
    "invalid",
    "denied",
    "rate_limited",
    "busy",
    "state",
    "no_route",
    "deadline",
    "verification",
    "failed",
    "cancelled",
];
const BOUNDS_MS: [u64; 12] = [1, 5, 10, 25, 50, 100, 250, 500, 1000, 2000, 5000, 10000];

impl Outcome {
    fn error(error: &HttpError) -> Self {
        match error.body["error"].as_str() {
            Some("RATE_LIMITED") => Self::RateLimited,
            Some("NO_ROUTE") => Self::NoRoute,
            Some("TENANT_POLICY_DENIED") => Self::Denied,
            Some("BUDGET_EXHAUSTED" | "TRAVERSAL_BUDGET_EXHAUSTED" | "SBF_SIMULATION_TIMEOUT") => {
                Self::Deadline
            }
            Some(
                "INDEPENDENT_SIMULATION_UNAVAILABLE"
                | "SIMULATION_FAILED"
                | "EXECUTION_SELECTION_HASH_MISMATCH"
                | "EXECUTION_ADAPTER_UNSUPPORTED",
            ) => Self::Verification,
            Some(
                "INVALID_REQUEST"
                | "INVALID_REQUEST_AMOUNT_MUST_BE_STRING"
                | "VERIFICATION_UNSUPPORTED"
                | "QUOTE_KIND_UNSUPPORTED"
                | "QUOTE_ADDRESSES_REQUIRED",
            ) => Self::Invalid,
            _ => match error.status {
                StatusCode::TOO_MANY_REQUESTS => Self::Busy,
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::CONFLICT => Self::State,
                StatusCode::UNPROCESSABLE_ENTITY => Self::Verification,
                _ => Self::Failed,
            },
        }
    }
}

#[derive(Default)]
struct Series {
    requests: AtomicU64,
    results: [AtomicU64; OUTCOMES.len()],
    total: Histogram,
    visits: AtomicU64,
    rpc: rpc_meter::Counts,
    stages: [Histogram; HISTOGRAM_STAGES],
}

fn rpc_fields(c: &rpc_meter::Counts) -> [(&'static str, &AtomicU64); 9] {
    [
        ("calls", &c.calls),
        ("success", &c.success),
        ("missing", &c.missing),
        ("failed", &c.failed),
        ("cancelled", &c.cancelled),
        ("elapsed_us", &c.elapsed_us),
        ("accounts", &c.accounts),
        ("storage_slots", &c.storage_slots),
        ("found_accounts", &c.found_accounts),
    ]
}

#[derive(Default)]
struct Histogram {
    duration_us: AtomicU64,
    // Store disjoint ranges. Cumulative exposition stays monotonic even
    // while requests complete on other worker threads.
    buckets: [AtomicU64; BOUNDS_MS.len() + 1],
}

impl Histogram {
    fn observe(&self, elapsed: Duration) {
        self.duration_us.fetch_add(
            elapsed.as_micros().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        let bucket = BOUNDS_MS.partition_point(|&ms| Duration::from_millis(ms) < elapsed);
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
    }

    fn publish(&self, output: &mut String, name: &str, key: &str) {
        let mut count = 0;
        for (index, bucket) in self.buckets.iter().enumerate() {
            count += bucket.load(Ordering::Relaxed);
            let le = BOUNDS_MS
                .get(index)
                .map_or_else(|| "+Inf".to_owned(), |ms| (*ms as f64 / 1000.).to_string());
            let _ = writeln!(output, "{name}_bucket{{{key},le=\"{le}\"}} {count}");
        }
        let _ = writeln!(output, "{name}_count{{{key}}} {count}");
        let _ = writeln!(
            output,
            "{name}_sum{{{key}}} {}",
            self.duration_us.load(Ordering::Relaxed) as f64 / 1_000_000.
        );
    }
}

impl Series {
    fn publish(&self, output: &mut String, prefix: &str, key: &str) {
        for (field, value) in rpc_fields(&self.rpc) {
            let _ = writeln!(
                output,
                "{prefix}rpc_{field}_total{{{key}}} {}",
                value.load(Ordering::Relaxed)
            );
        }
        let _ = writeln!(
            output,
            "{prefix}worker_traversal_visits_total{{{key}}} {}",
            self.visits.load(Ordering::Relaxed)
        );
        let _ = writeln!(
            output,
            "{prefix}mode_requests_total{{{key}}} {}",
            self.requests.load(Ordering::Relaxed)
        );
        for (counter, result) in self.results.iter().zip(OUTCOMES) {
            let _ = writeln!(
                output,
                "{prefix}mode_results_total{{{key},result=\"{result}\"}} {}",
                counter.load(Ordering::Relaxed)
            );
        }
        self.total
            .publish(output, &format!("{prefix}mode_duration_seconds"), key);
        let stage_name = format!("{prefix}stage_duration_seconds");
        for (timer, stage) in self.stages.iter().zip(STAGES) {
            timer.publish(output, &stage_name, &format!("{key},stage=\"{stage}\""));
        }
    }
}

const MODES: [&str; 3] = ["FAST", "VERIFIED", "INVALID"];

#[derive(Default)]
struct ChainSeries {
    series: Series,
    quality: quality_metrics::ChainQuality,
    final_checks: FinalChecks,
}

type ChainModes = [OnceLock<Arc<ChainSeries>>; MODES.len()];

#[derive(Default)]
pub(super) struct Modes {
    totals: [Series; MODES.len()],
    chains: BTreeMap<String, ChainModes>,
    other: ChainModes,
}

impl Modes {
    pub(super) fn new(chains: impl Iterator<Item = String>) -> Self {
        Self {
            chains: chains.map(|chain| (chain, ChainModes::default())).collect(),
            ..Self::default()
        }
    }

    // Never retain a chain supplied by a client. Allocate histograms only for
    // combinations observed by this process, including a single fallback chain.
    fn chain(&self, chain: &str, mode: Mode) -> &Arc<ChainSeries> {
        let modes = self.chains.get(chain).unwrap_or(&self.other);
        modes[mode as usize].get_or_init(Arc::default)
    }

    pub(super) fn prometheus(&self) -> String {
        let mut output = String::from("# TYPE xone_quote_mode_duration_seconds histogram\n");
        output.push_str("# TYPE xone_quote_stage_duration_seconds histogram\n");
        for (series, label) in self.totals.iter().zip(MODES) {
            series.publish(
                &mut output,
                "xone_quote_",
                &format!("verification=\"{label}\""),
            );
        }
        output.push_str("# TYPE xone_quote_chain_mode_duration_seconds histogram\n");
        output.push_str("# TYPE xone_quote_chain_stage_duration_seconds histogram\n");
        output.push_str("# TYPE xone_quote_chain_final_verifications_total counter\n");
        let chains = self.chains.iter().map(|(key, value)| (key.as_str(), value));
        for (chain, modes) in chains.chain([("__other__", &self.other)]) {
            for (cell, label) in modes.iter().zip(MODES) {
                if let Some(entry) = cell.get() {
                    let key = format!("chain={chain:?},verification=\"{label}\"");
                    entry.series.publish(&mut output, "xone_quote_chain_", &key);
                    entry.quality.publish(&mut output, &key);
                    entry.final_checks.publish(
                        &mut output,
                        "xone_quote_chain_final_verifications_total",
                        &format!("{key},"),
                    );
                }
            }
        }
        output
    }
}

const VERDICTS: [&str; 5] = ["success", "rejected", "unavailable", "timeout", "cancelled"];

#[derive(Clone, Copy)]
enum Verdict {
    Success,
    Rejected,
    Unavailable,
    Timeout,
    Cancelled,
}

impl Verdict {
    fn from_code(code: &str) -> Self {
        match code {
            "SIMULATION_DEADLINE" | "SIMULATION_TIMEOUT" | "BUDGET_EXHAUSTED" => Self::Timeout,
            "SIMULATION_CANCELLED" => Self::Cancelled,
            "SIMULATION_FAILED"
            | "EVM_NODE_SIMULATION_MISMATCH"
            | "SIMULATION_OBSERVATION_MISMATCH"
            | "SIMULATION_BALANCE_DIRECTION"
            | "SIMULATION_BINDING_MISMATCH"
            | "SIMULATION_CODE_MISMATCH"
            | "EXECUTION_SELECTION_HASH_MISMATCH"
            | "SOLANA_CANDIDATE_COST_BINDING"
            | "SOLANA_CANDIDATE_ROUTE_BINDING" => Self::Rejected,
            // No affirmative settlement verdict, e.g. missing evidence,
            // reorgs, worker transport failures or unsupported execution.
            _ => Self::Unavailable,
        }
    }
}

#[derive(Default)]
pub(super) struct FinalChecks {
    evm: Arc<CheckCounts>,
    solana: Arc<CheckCounts>,
}

impl FinalChecks {
    pub(super) fn prometheus(&self) -> String {
        let mut output = String::from("# TYPE xone_quote_final_verifications_total counter\n");
        self.publish(&mut output, "xone_quote_final_verifications_total", "");
        output
    }

    fn publish(&self, output: &mut String, name: &str, labels: &str) {
        for (engine, counts) in [("evm", &self.evm), ("solana", &self.solana)] {
            for (result, count) in VERDICTS.iter().zip(&counts.0) {
                let _ = writeln!(
                    output,
                    "{name}{{{labels}engine=\"{engine}\",result=\"{result}\"}} {}",
                    count.load(Ordering::Relaxed)
                );
            }
        }
    }

    pub(super) fn begin_evm(&self) -> FinalCheck<'_> {
        self.begin(|checks| &checks.evm)
    }

    pub(super) fn begin_solana(&self) -> FinalCheck<'_> {
        self.begin(|checks| &checks.solana)
    }

    fn begin(&self, select: fn(&Self) -> &Arc<CheckCounts>) -> FinalCheck<'_> {
        FinalCheck {
            counts: select(self),
            // Capture the HTTP origin now, since a cancelled future may be
            // dropped outside the task-local scope.
            chain: TIMINGS
                .try_with(|t| select(&t.chain.final_checks).clone())
                .ok(),
            original: None,
            verdict: Verdict::Cancelled,
        }
    }
}

#[derive(Default)]
struct CheckCounts([AtomicU64; VERDICTS.len()]);

pub(super) struct FinalCheck<'a> {
    counts: &'a CheckCounts,
    chain: Option<Arc<CheckCounts>>,
    original: Option<Verdict>,
    verdict: Verdict,
}

impl FinalCheck<'_> {
    // HTTP errors collapse worker outages and settlement mismatches to the
    // same public code. Keep the underlying distinction local to the attempt.
    pub(super) fn worker_error(&mut self, code: &str) {
        self.original = Some(Verdict::from_code(code));
    }

    pub(super) fn finish<T>(mut self, result: Result<T>) -> Result<T> {
        self.verdict = match &result {
            Ok(_) => Verdict::Success,
            Err(error) => self
                .original
                .unwrap_or_else(|| Verdict::from_code(&error.0)),
        };
        result
    }
}

impl Drop for FinalCheck<'_> {
    fn drop(&mut self) {
        self.counts.0[self.verdict as usize].fetch_add(1, Ordering::Relaxed);
        if let Some(chain) = &self.chain {
            chain.0[self.verdict as usize].fetch_add(1, Ordering::Relaxed);
        }
    }
}

// Only the original bounded set gets per-chain Prometheus histograms.
const HISTOGRAM_STAGES: usize = Stage::Simulation as usize + 1;
// Search and allocation run inside worker, and math can run inside either.
// Simulation can also nest in other phases. Stage samples accumulate retries.
const STAGES: [&str; 17] = [
    "queue", "search", "math", "allocation", "simulation", "view", "admission",
    "cache_lookup", "prepare", "worker", "resume", "response", "binding", "cache_lock",
    "publish", "final_checks", "owner_head",
];

#[derive(Clone, Copy)]
pub(super) enum Stage {
    Queue,
    Search,
    Math,
    Allocation,
    Simulation,
    View,
    Admission,
    CacheLookup,
    Prepare,
    Worker,
    Resume,
    Response,
    Binding,
    CacheLock,
    Publish,
    FinalChecks,
    OwnerHead,
}

tokio::task_local! {
    static TIMINGS: Arc<Timings>;
}

// An HTTP timeout may precede the end of the blocking computation. The last
// owner publishes a single accumulated sample per stage actually entered.
struct Timings {
    metrics: Arc<Metrics>,
    chain: Arc<ChainSeries>,
    trace: Option<Arc<quote_trace::Trace>>,
    mode: Mode,
    rpc: Arc<rpc_meter::Counts>,
    client: OnceLock<Result<reqwest::Client>>,
    nanos: [AtomicU64; STAGES.len()],
}

impl Timings {
    async fn scope<F: Future>(self: Arc<Self>, work: F) -> F::Output {
        let rpc = self.rpc.clone();
        TIMINGS
            .scope(self, rpc_meter::ACTIVE.scope(rpc, work))
            .await
    }

    fn series(&self) -> [&Series; 2] {
        [
            &self.metrics.modes.totals[self.mode as usize],
            &self.chain.series,
        ]
    }

    fn add(&self, stage: Stage, elapsed: Duration) {
        self.nanos[stage as usize].fetch_add(
            elapsed.as_nanos().clamp(1, u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }
}

impl Drop for Timings {
    fn drop(&mut self) {
        if self.rpc.calls.load(Ordering::Relaxed) != 0 {
            for series in self.series() {
                for ((_, target), (_, source)) in rpc_fields(&series.rpc)
                    .into_iter()
                    .zip(rpc_fields(&self.rpc))
                {
                    target.fetch_add(source.load(Ordering::Relaxed), Ordering::Relaxed);
                }
            }
        }
        if let Some(trace) = &self.trace {
            trace.stages(STAGES.into_iter().zip(&self.nanos));
        }
        for (stage, nanos) in self.nanos.iter().take(HISTOGRAM_STAGES).enumerate() {
            let elapsed = nanos.load(Ordering::Relaxed);
            if elapsed != 0 {
                for series in self.series() {
                    series.stages[stage].observe(Duration::from_nanos(elapsed));
                }
            }
        }
    }
}

pub(super) struct Timer(Arc<Timings>, Stage, Instant);

impl Drop for Timer {
    fn drop(&mut self) {
        let end = Instant::now();
        self.0.add(self.1, end.duration_since(self.2));
        if matches!(self.1, Stage::Worker) {
            if let Some(trace) = &self.0.trace {
                trace.worker(self.2, end);
            }
        }
    }
}

impl Stage {
    pub(super) fn start(self) -> Option<Timer> {
        TIMINGS
            .try_with(|t| Timer(t.clone(), self, Instant::now()))
            .ok()
    }
}

// Keep connections only for the lifetime of this quote. Each read still
// sends its own request and checks the response against its own budget.
pub(super) fn rpc_client(
    build: impl FnOnce() -> Result<reqwest::Client>,
) -> Result<reqwest::Client> {
    match TIMINGS.try_with(Arc::clone) {
        Ok(timing) => timing.client.get_or_init(build).clone(),
        Err(_) => build(),
    }
}

// Tokio does not propagate task locals when spawning a new future.
pub(super) fn inherit<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let timing = TIMINGS.try_with(Arc::clone).ok();
    async move {
        match timing {
            Some(timing) => timing.scope(work).await,
            None => work.await,
        }
    }
}

pub(super) fn spawn<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let timing = TIMINGS.try_with(Arc::clone).ok();
    let queue = Stage::Queue.start();
    tokio::task::spawn_blocking(move || {
        drop(queue);
        let Some(timing) = timing else { return work() };
        TIMINGS.sync_scope(timing.clone(), || {
            rpc_meter::ACTIVE.sync_scope(timing.rpc.clone(), || {
                xone_protocol_math::work_budget::count_visits(
                    || xone_routing::path_time::measure(work, |d| timing.add(Stage::Math, d)),
                    |visits| {
                        for series in timing.series() {
                            series.visits.fetch_add(visits, Ordering::Relaxed);
                        }
                    },
                )
            })
        })
    })
}

pub(super) fn spawn_quote<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> tokio::task::JoinHandle<(Result<T>, Instant)> {
    spawn(move || {
        let worker = Stage::Worker.start();
        let result = work();
        drop(worker);
        (result, Instant::now())
    })
}

pub(super) async fn finish_quote<T>(
    task: tokio::task::JoinHandle<(Result<T>, Instant)>,
    deadline: Instant,
) -> Result<T> {
    let (result, finished) = tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), task)
        .await
        .map_err(|_| err("BUDGET_EXHAUSTED"))?
        .map_err(|_| err("COMPUTE_TASK_FAILED"))?;
    // Charge only the completed result's handoff. A detached worker retains
    // its own stage samples, but has no resumed caller to charge.
    let elapsed = finished.elapsed();
    let _ = TIMINGS.try_with(|timing| timing.add(Stage::Resume, elapsed));
    result
}

struct Observation<'a> {
    metrics: &'a Metrics,
    chain: &'a ChainSeries,
    mode: Mode,
    start: Instant,
    admitted: bool,
    outcome: Outcome,
}

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        let end = Instant::now();
        let elapsed = end.duration_since(self.start);
        for series in [
            &self.metrics.modes.totals[self.mode as usize],
            &self.chain.series,
        ] {
            series.results[self.outcome as usize].fetch_add(1, Ordering::Relaxed);
            series.total.observe(elapsed);
        }
        quote_trace::outcome(
            MODES[self.mode as usize],
            OUTCOMES[self.outcome as usize],
            self.start,
            end,
        );
        if self.admitted {
            let counter = if self.outcome == Outcome::Success {
                &self.metrics.succeeded
            } else {
                &self.metrics.failed
            };
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }
}

type Reply = std::result::Result<Json<Value>, HttpError>;

pub(super) enum Endpoint {
    ExactIn,
    ExactOut,
    Unified,
}

impl Endpoint {
    // Only inspect failed, charged requests. Named fields reject duplicate
    // amounts and leave unrelated fields unallocated. Never execute this view.
    fn decode_error(&self, body: &[u8]) -> &'static str {
        // A serde struct also accepts positional arrays, which have no named amount.
        if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return "INVALID_REQUEST";
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Input {
            sell_amount: Value,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Output {
            buy_amount: Value,
            max_sell_amount: Value,
        }
        let wrong_type = match self {
            Self::ExactIn => serde_json::from_slice::<Input>(body)
                .is_ok_and(|r| !r.sell_amount.is_string()),
            Self::ExactOut => serde_json::from_slice::<Output>(body)
                .is_ok_and(|r| !r.buy_amount.is_string() || !r.max_sell_amount.is_string()),
            Self::Unified => false,
        };
        if wrong_type {
            "INVALID_REQUEST_AMOUNT_MUST_BE_STRING"
        } else {
            "INVALID_REQUEST"
        }
    }
}

pub(super) async fn respond<'a, T: serde::de::DeserializeOwned, F: Future<Output = Reply>>(
    api: &'a Api,
    headers: &HeaderMap,
    body: &[u8],
    endpoint: Endpoint,
    fields: fn(&T) -> (&str, &str, &str, Option<&Constraints>),
    execute: impl FnOnce(T, Admission<'a>) -> F,
) -> Reply {
    let start = Instant::now();
    let admission = api.principal(headers).map_err(failure)?;
    // Decode the bounded body once. Do not meter a lossy projection that
    // might disagree with the executed request on duplicate fields.
    let request = serde_json::from_slice::<T>(body);
    let (chain, mode, allowed, known_kind) = match &request {
        Ok(value) => {
            let (chain, kind, verification, constraints) = fields(value);
            (
                chain,
                Mode::parse(verification),
                admission
                    .check_request(chain, kind, verification, constraints)
                    .is_ok(),
                matches!(kind, "EXACT_IN" | "EXACT_OUT"),
            )
        }
        Err(_) => ("", Mode::Invalid, false, false),
    };
    let chain = api.metrics.modes.chain(chain, mode);
    let mut observation = Observation {
        metrics: &api.metrics,
        chain,
        mode,
        start,
        admitted: false,
        outcome: Outcome::Cancelled,
    };
    for series in [&api.metrics.modes.totals[mode as usize], &chain.series] {
        series.requests.fetch_add(1, Ordering::Relaxed);
    }
    // Malformed and out-of-scope calls still cost the principal its normal
    // allowance. They cannot drain another tenant's verification capacity.
    let charge = (allowed && mode != Mode::Invalid).then_some(mode);
    if let Err(error) = api.charge_with_mode(admission, Bucket::Quote, charge) {
        observation.outcome = Outcome::error(&error);
        return Err(error);
    }
    observation.admitted = true;
    api.metrics.requests.fetch_add(1, Ordering::Relaxed);
    let reply = match request {
        Ok(_) if allowed && !known_kind => Err(failure(err("INVALID_REQUEST"))),
        Ok(value) => {
            let timing = Arc::new(Timings {
                metrics: api.metrics.clone(),
                chain: chain.clone(),
                trace: quote_trace::current(),
                mode,
                rpc: Arc::default(),
                client: OnceLock::new(),
                nanos: Default::default(),
            });
            timing.scope(execute(value, admission)).await
        }
        Err(_) => Err(failure(err(endpoint.decode_error(body)))),
    };
    observation.outcome = match &reply {
        Err(error) => {
            let code = error.body["error"].as_str().unwrap_or_default();
            api.metrics.quality.failure(code);
            chain.quality.failure(code);
            Outcome::error(error)
        }
        Ok(Json(value))
            if mode == Mode::Verified
                && (value["verification"]["level"] != "VERIFIED"
                    || value["verification"]["success"] != true) =>
        {
            observation.outcome = Outcome::Verification;
            api.metrics
                .quality
                .failure("INDEPENDENT_SIMULATION_UNAVAILABLE");
            chain.quality.failure("INDEPENDENT_SIMULATION_UNAVAILABLE");
            return Err(failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")));
        }
        Ok(Json(value)) => {
            api.metrics
                .quality
                .observe_with_chain(value, &chain.quality);
            quote_trace::success(value);
            Outcome::Success
        }
    };
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quote_rpc_is_scoped_to_one_request_across_spawn_and_cancellation() {
        let metrics = Arc::new(Metrics {
            modes: Modes::new(["evm:1".into(), "evm:56".into()].into_iter()),
            ..Metrics::default()
        });
        let scope = |chain: &str| {
            Arc::new(Timings {
                metrics: metrics.clone(),
                chain: metrics.modes.chain(chain, Mode::Fast).clone(),
                trace: None,
                mode: Mode::Fast,
                rpc: Arc::default(),
                client: OnceLock::new(),
                nanos: Default::default(),
            })
        };
        let builds = AtomicU64::new(0);
        let client = || {
            rpc_client(|| {
                builds.fetch_add(1, Ordering::Relaxed);
                Ok(reqwest::Client::new())
            })
            .unwrap()
        };
        let (pending, ready) = scope("evm:1")
            .scope(async {
                let _first = client();
                spawn(|| {
                    let _shared = rpc_client(|| panic!("unexpected client build")).unwrap();
                    tokio::runtime::Handle::current().block_on(async {
                        rpc_meter::start("eth_getProof", &json!(["owner", ["slot"]]))
                            .unwrap()
                            .finish(Some(&json!({})));
                    });
                })
                .await
                .unwrap();
                let (started, ready) = tokio::sync::oneshot::channel();
                let pending = tokio::spawn(inherit(async move {
                    let _call = rpc_meter::start("eth_getBalance", &json!([])).unwrap();
                    started.send(()).unwrap();
                    std::future::pending::<()>().await;
                }));
                (pending, ready)
            })
            .await;
        ready.await.unwrap();
        scope("evm:56")
            .scope(async {
                let _second = client();
                rpc_meter::start("eth_getCode", &json!([]))
                    .unwrap()
                    .finish(None);
                pending.abort();
                assert!(pending.await.unwrap_err().is_cancelled());
            })
            .await;
        assert_eq!(builds.load(Ordering::Relaxed), 2);
        assert!(rpc_meter::start("eth_getBalance", &json!([])).is_none());
        let text = metrics.modes.prometheus();
        for (name, first, second) in [
            ("calls", 2, 1),
            ("success", 1, 0),
            ("cancelled", 1, 0),
            ("failed", 0, 1),
            ("accounts", 1, 0),
            ("storage_slots", 1, 0),
            ("found_accounts", 1, 0),
        ] {
            assert!(text.contains(&format!(
                "xone_quote_rpc_{name}_total{{verification=\"FAST\"}} {}\n",
                first + second
            )));
            for (chain, expected) in [("evm:1", first), ("evm:56", second)] {
                assert!(text.contains(&format!(
                    "xone_quote_chain_rpc_{name}_total{{chain=\"{chain}\",verification=\"FAST\"}} {expected}\n"
                )));
            }
        }
    }

    #[tokio::test]
    async fn completed_and_detached_work_preserve_the_originating_mode() {
        let metrics = Arc::new(Metrics {
            modes: Modes::new(["evm:1".into(), "evm:56".into()].into_iter()),
            ..Metrics::default()
        });
        let start = |chain: &str, mode| {
            Arc::new(Timings {
                metrics: metrics.clone(),
                chain: metrics.modes.chain(chain, mode).clone(),
                trace: None,
                mode,
                rpc: Arc::default(),
                client: OnceLock::new(),
                nanos: Default::default(),
            })
        };
        let (release, gate) = std::sync::mpsc::channel();
        let handle = TIMINGS.sync_scope(start("evm:1", Mode::Fast), move || {
            spawn(move || {
                gate.recv().unwrap();
                for _ in 0..2 {
                    let _timer = Stage::Search.start();
                }
            })
        });
        TIMINGS
            .scope(start("evm:56", Mode::Verified), async {
                let _timer = Stage::Simulation.start();
                release.send(()).unwrap();
                handle.await.unwrap();
            })
            .await;
        assert!(Stage::Search.start().is_none());
        let text = metrics.modes.prometheus();
        for (mode, stage, expected) in [
            ("FAST", "queue", 1),
            ("FAST", "search", 1),
            ("FAST", "simulation", 0),
            ("VERIFIED", "search", 0),
            ("VERIFIED", "simulation", 1),
        ] {
            assert!(text.contains(&format!(
                "xone_quote_stage_duration_seconds_count{{verification=\"{mode}\",stage=\"{stage}\"}} {expected}\n"
            )));
            let chain = if mode == "FAST" { "evm:1" } else { "evm:56" };
            assert!(text.contains(&format!(
                "xone_quote_chain_stage_duration_seconds_count{{chain=\"{chain}\",verification=\"{mode}\",stage=\"{stage}\"}} {expected}\n"
            )));
        }
        assert!(!text.contains("chain=\"evm:56\",verification=\"FAST\""));
    }

    #[tokio::test]
    async fn final_checks_keep_the_http_origin_after_leaving_the_scope() {
        let metrics = Arc::new(Metrics {
            modes: Modes::new(["evm:1".into()].into_iter()),
            ..Metrics::default()
        });
        let timing = Arc::new(Timings {
            metrics: metrics.clone(),
            chain: metrics.modes.chain("evm:1", Mode::Verified).clone(),
            trace: None,
            mode: Mode::Verified,
            rpc: Arc::default(),
            client: OnceLock::new(),
            nanos: Default::default(),
        });
        let pending = TIMINGS
            .scope(timing, async {
                metrics.final_checks.begin_evm().finish(Ok(())).unwrap();
                metrics.final_checks.begin_evm()
            })
            .await;
        drop(pending);
        // Direct calls without HTTP context update only the process total.
        drop(metrics.final_checks.begin_evm());
        let text = metrics.modes.prometheus();
        for result in ["success", "cancelled"] {
            assert!(text.contains(&format!(
                "xone_quote_chain_final_verifications_total{{chain=\"evm:1\",verification=\"VERIFIED\",engine=\"evm\",result=\"{result}\"}} 1\n"
            )));
        }
        assert!(metrics.final_checks.prometheus().contains(
            "xone_quote_final_verifications_total{engine=\"evm\",result=\"cancelled\"} 2\n"
        ));
    }

    #[test]
    fn final_verdicts_count_each_attempt_and_preserve_worker_failures() {
        let checks = FinalChecks::default();
        let mut outage = checks.begin_evm();
        outage.worker_error("SIMULATION_WORKER_IO");
        let failure: Result<()> = outage.finish(Err(err("SIMULATION_FAILED")));
        assert_eq!(failure.unwrap_err().0, "SIMULATION_FAILED");
        let mut rejected = checks.begin_evm();
        rejected.worker_error("EVM_NODE_SIMULATION_MISMATCH");
        rejected
            .finish::<()>(Err(err("SIMULATION_FAILED")))
            .unwrap_err();
        checks.begin_evm().finish(Ok(())).unwrap();
        drop(checks.begin_evm());
        checks
            .begin_solana()
            .finish::<()>(Err(err("BUDGET_EXHAUSTED")))
            .unwrap_err();
        checks
            .begin_solana()
            .finish::<()>(Err(err("SOLANA_CANDIDATE_ROUTE_BINDING")))
            .unwrap_err();
        assert_eq!(
            checks.evm.0.each_ref().map(|n| n.load(Ordering::Relaxed)),
            [1, 1, 1, 0, 1]
        );
        assert_eq!(
            checks
                .solana
                .0
                .each_ref()
                .map(|n| n.load(Ordering::Relaxed)),
            [0, 1, 0, 1, 0]
        );
    }

    #[test]
    fn dropped_verified_observation_closes_both_counters_once() {
        let metrics = Metrics::default();
        drop(Observation {
            metrics: &metrics,
            chain: metrics.modes.chain("unknown", Mode::Verified),
            mode: Mode::Verified,
            start: Instant::now(),
            admitted: true,
            outcome: Outcome::Cancelled,
        });
        assert_eq!(metrics.failed.load(Ordering::Relaxed), 1);
        assert_eq!(metrics.succeeded.load(Ordering::Relaxed), 0);
        let text = metrics.modes.prometheus();
        assert!(text.contains(
            "xone_quote_mode_results_total{verification=\"VERIFIED\",result=\"cancelled\"} 1\n"
        ));
        assert!(
            text.contains("xone_quote_mode_duration_seconds_count{verification=\"VERIFIED\"} 1\n")
        );
        assert!(text.contains("xone_quote_mode_duration_seconds_count{verification=\"FAST\"} 0\n"));
        assert!(text.contains(
            "xone_quote_chain_mode_results_total{chain=\"__other__\",verification=\"VERIFIED\",result=\"cancelled\"} 1\n"
        ));
        assert!(text.contains(
            "xone_quote_chain_mode_duration_seconds_count{chain=\"__other__\",verification=\"VERIFIED\"} 1\n"
        ));
    }
}
