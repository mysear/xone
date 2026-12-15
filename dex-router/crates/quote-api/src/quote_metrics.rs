//! One observation per authenticated HTTP request across all quote routes.
use super::*;
use std::{fmt::Write, future::Future};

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
    stages: [Histogram; STAGES.len()],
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

#[derive(Default)]
pub(super) struct Modes([Series; 3]);

impl Modes {
    pub(super) fn prometheus(&self) -> String {
        let mut output = String::from("# TYPE xone_quote_mode_duration_seconds histogram\n");
        output.push_str("# TYPE xone_quote_stage_duration_seconds histogram\n");
        for (series, label) in self.0.iter().zip(["FAST", "VERIFIED", "INVALID"]) {
            let key = format!("verification=\"{label}\"");
            let _ = writeln!(
                output,
                "xone_quote_worker_traversal_visits_total{{{key}}} {}",
                series.visits.load(Ordering::Relaxed)
            );
            let _ = writeln!(
                output,
                "xone_quote_mode_requests_total{{{key}}} {}",
                series.requests.load(Ordering::Relaxed)
            );
            for (counter, result) in series.results.iter().zip(OUTCOMES) {
                let _ = writeln!(
                    output,
                    "xone_quote_mode_results_total{{{key},result=\"{result}\"}} {}",
                    counter.load(Ordering::Relaxed)
                );
            }
            series
                .total
                .publish(&mut output, "xone_quote_mode_duration_seconds", &key);
            for (timer, stage) in series.stages.iter().zip(STAGES) {
                timer.publish(
                    &mut output,
                    "xone_quote_stage_duration_seconds",
                    &format!("{key},stage=\"{stage}\""),
                );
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
    pub(super) evm: CheckCounts,
    pub(super) solana: CheckCounts,
}

impl FinalChecks {
    pub(super) fn prometheus(&self) -> String {
        let mut output = String::from("# TYPE xone_quote_final_verifications_total counter\n");
        for (engine, counts) in [("evm", &self.evm), ("solana", &self.solana)] {
            for (result, count) in VERDICTS.iter().zip(&counts.0) {
                let _ = writeln!(output,
                    "xone_quote_final_verifications_total{{engine=\"{engine}\",result=\"{result}\"}} {}",
                    count.load(Ordering::Relaxed));
            }
        }
        output
    }
}

#[derive(Default)]
pub(super) struct CheckCounts([AtomicU64; VERDICTS.len()]);

impl CheckCounts {
    pub(super) fn begin(&self) -> FinalCheck<'_> {
        FinalCheck {
            counts: self,
            original: None,
            verdict: Verdict::Cancelled,
        }
    }
}

pub(super) struct FinalCheck<'a> {
    counts: &'a CheckCounts,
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
    }
}

const STAGES: [&str; 5] = ["queue", "search", "math", "allocation", "simulation"];

#[derive(Clone, Copy)]
pub(super) enum Stage {
    Queue,
    Search,
    Math,
    Allocation,
    Simulation,
}

tokio::task_local! {
    static TIMINGS: Arc<Timings>;
}

// An HTTP timeout may precede the end of the blocking computation. The last
// owner publishes a single accumulated sample per stage actually entered.
struct Timings {
    metrics: Arc<Metrics>,
    trace: Option<Arc<quote_trace::Trace>>,
    mode: Mode,
    nanos: [AtomicU64; STAGES.len()],
}

impl Timings {
    fn series(&self) -> &Series {
        &self.metrics.modes.0[self.mode as usize]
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
        if let Some(trace) = &self.trace {
            trace.stages(STAGES.into_iter().zip(&self.nanos));
        }
        for (nanos, histogram) in self.nanos.iter().zip(&self.series().stages) {
            let elapsed = nanos.load(Ordering::Relaxed);
            if elapsed != 0 {
                histogram.observe(Duration::from_nanos(elapsed));
            }
        }
    }
}

pub(super) struct Timer(Arc<Timings>, Stage, Instant);

impl Drop for Timer {
    fn drop(&mut self) {
        self.0.add(self.1, self.2.elapsed());
    }
}

impl Stage {
    pub(super) fn start(self) -> Option<Timer> {
        TIMINGS
            .try_with(|t| Timer(t.clone(), self, Instant::now()))
            .ok()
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
            xone_protocol_math::work_budget::count_visits(
                || xone_routing::path_time::measure(work, |d| timing.add(Stage::Math, d)),
                |visits| {
                    timing.series().visits.fetch_add(visits, Ordering::Relaxed);
                },
            )
        })
    })
}

struct Observation<'a> {
    metrics: &'a Metrics,
    mode: Mode,
    start: Instant,
    admitted: bool,
    outcome: Outcome,
}

impl Drop for Observation<'_> {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed();
        let series = &self.metrics.modes.0[self.mode as usize];
        series.results[self.outcome as usize].fetch_add(1, Ordering::Relaxed);
        series.total.observe(elapsed);
        quote_trace::outcome(
            ["FAST", "VERIFIED", "INVALID"][self.mode as usize],
            OUTCOMES[self.outcome as usize],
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

pub(super) async fn respond<'a, T: serde::de::DeserializeOwned, F: Future<Output = Reply>>(
    api: &'a Api,
    headers: &HeaderMap,
    body: &[u8],
    invalid: &'static str,
    fields: fn(&T) -> (&str, &str, &str, Option<&Constraints>),
    execute: impl FnOnce(T, Admission<'a>) -> F,
) -> Reply {
    let start = Instant::now();
    let admission = api.principal(headers).map_err(failure)?;
    // Decode the bounded body once. Do not meter a lossy projection that
    // might disagree with the executed request on duplicate fields.
    let request = serde_json::from_slice::<T>(body);
    let (mode, allowed) = match &request {
        Ok(value) => {
            let (chain, kind, verification, constraints) = fields(value);
            (
                Mode::parse(verification),
                admission
                    .check_request(chain, kind, verification, constraints)
                    .is_ok(),
            )
        }
        Err(_) => (Mode::Invalid, false),
    };
    let mut observation = Observation {
        metrics: &api.metrics,
        mode,
        start,
        admitted: false,
        outcome: Outcome::Cancelled,
    };
    api.metrics.modes.0[mode as usize]
        .requests
        .fetch_add(1, Ordering::Relaxed);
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
        Ok(value) => {
            let timing = Arc::new(Timings {
                metrics: api.metrics.clone(),
                trace: quote_trace::current(),
                mode,
                nanos: Default::default(),
            });
            TIMINGS.scope(timing, execute(value, admission)).await
        }
        Err(_) => Err(failure(err(invalid))),
    };
    observation.outcome = match &reply {
        Err(error) => {
            api.metrics
                .quality
                .failure(error.body["error"].as_str().unwrap_or_default());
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
            return Err(failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")));
        }
        Ok(Json(value)) => {
            api.metrics.quality.observe(value);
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
    async fn completed_and_detached_work_preserve_the_originating_mode() {
        let metrics = Arc::new(Metrics::default());
        let start = |mode| {
            Arc::new(Timings {
                metrics: metrics.clone(),
                trace: None,
                mode,
                nanos: Default::default(),
            })
        };
        let (release, gate) = std::sync::mpsc::channel();
        let handle = TIMINGS
            .scope(start(Mode::Fast), async move {
                spawn(move || {
                    gate.recv().unwrap();
                    for _ in 0..2 {
                        let _timer = Stage::Search.start();
                    }
                })
            })
            .await;
        TIMINGS
            .scope(start(Mode::Verified), async {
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
        }
    }
    #[test]
    fn final_verdicts_count_each_attempt_and_preserve_worker_failures() {
        let checks = FinalChecks::default();
        let mut outage = checks.evm.begin();
        outage.worker_error("SIMULATION_WORKER_IO");
        let failure: Result<()> = outage.finish(Err(err("SIMULATION_FAILED")));
        assert_eq!(failure.unwrap_err().0, "SIMULATION_FAILED");
        let mut rejected = checks.evm.begin();
        rejected.worker_error("EVM_NODE_SIMULATION_MISMATCH");
        rejected
            .finish::<()>(Err(err("SIMULATION_FAILED")))
            .unwrap_err();
        checks.evm.begin().finish(Ok(())).unwrap();
        drop(checks.evm.begin());
        checks
            .solana
            .begin()
            .finish::<()>(Err(err("BUDGET_EXHAUSTED")))
            .unwrap_err();
        checks
            .solana
            .begin()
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
    }
}
