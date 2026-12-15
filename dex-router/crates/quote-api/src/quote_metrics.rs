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
    duration_us: AtomicU64,
    // Store disjoint ranges. Cumulative exposition stays monotonic even
    // while requests complete on other worker threads.
    buckets: [AtomicU64; BOUNDS_MS.len() + 1],
}

#[derive(Default)]
pub(super) struct Modes([Series; 3]);

impl Modes {
    pub(super) fn prometheus(&self) -> String {
        let mut output = String::from("# TYPE xone_quote_mode_duration_seconds histogram\n");
        for (series, label) in self.0.iter().zip(["FAST", "VERIFIED", "INVALID"]) {
            let key = format!("verification=\"{label}\"");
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
            let mut count = 0;
            for (index, bucket) in series.buckets.iter().enumerate() {
                count += bucket.load(Ordering::Relaxed);
                let le = BOUNDS_MS
                    .get(index)
                    .map_or_else(|| "+Inf".to_owned(), |ms| (*ms as f64 / 1000.).to_string());
                let _ = writeln!(
                    output,
                    "xone_quote_mode_duration_seconds_bucket{{{key},le=\"{le}\"}} {count}"
                );
            }
            let _ = writeln!(
                output,
                "xone_quote_mode_duration_seconds_count{{{key}}} {count}"
            );
            let _ = writeln!(
                output,
                "xone_quote_mode_duration_seconds_sum{{{key}}} {}",
                series.duration_us.load(Ordering::Relaxed) as f64 / 1_000_000.
            );
        }
        output
    }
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
        series.duration_us.fetch_add(
            elapsed.as_micros().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        let bucket = BOUNDS_MS.partition_point(|&ms| Duration::from_millis(ms) < elapsed);
        series.buckets[bucket].fetch_add(1, Ordering::Relaxed);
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
        Ok(value) => execute(value, admission).await,
        Err(_) => Err(failure(err(invalid))),
    };
    observation.outcome = match &reply {
        Err(error) => Outcome::error(error),
        Ok(Json(value))
            if mode == Mode::Verified
                && (value["verification"]["level"] != "VERIFIED"
                    || value["verification"]["success"] != true) =>
        {
            observation.outcome = Outcome::Verification;
            return Err(failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")));
        }
        Ok(_) => Outcome::Success,
    };
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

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
