//! One server-owned span per HTTP quote. No request headers, credentials,
//! amounts, route payloads, raw errors or user addresses enter this log.
use super::*;
use axum::{extract::Request, middleware::Next, response::Response};
use ring::rand::{SecureRandom, SystemRandom};
use sha2::{Digest, Sha256};

// Shared across handlers, meaningful only within one Router process.
static ORIGIN: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

pub(super) struct Policy {
    logger: Option<Logger>,
    every: u64,
    metrics: Arc<Metrics>,
}

impl Policy {
    pub(super) fn new(api: &Api) -> Arc<Self> {
        std::sync::LazyLock::force(&ORIGIN);
        let logging = &api.config.config.logging;
        Arc::new(Self {
            logger: matches!(logging.level.as_str(), "info" | "debug").then(|| api.logger.clone()),
            every: logging.trace_sample_every.unwrap_or(1).max(1).into(),
            metrics: api.metrics.clone(),
        })
    }
}

fn ids() -> String {
    let mut bytes = [0; 24];
    if SystemRandom::new().fill(&mut bytes).is_err()
        || bytes[..16] == [0; 16]
        || bytes[16..] == [0; 8]
    {
        // Correlation only. Entropy failure must not deny a quote.
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let digest = Sha256::new()
            .chain_update(now_ms().to_be_bytes())
            .chain_update(std::process::id().to_be_bytes())
            .chain_update(NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes())
            .finalize();
        bytes.copy_from_slice(&digest[..24]);
    }
    hex::encode(bytes)
}

tokio::task_local! {
    static ACTIVE: Arc<Trace>;
}

pub(super) fn current() -> Option<Arc<Trace>> {
    ACTIVE.try_with(Arc::clone).ok()
}

#[derive(Default)]
enum WorkerSpan {
    #[default]
    Absent,
    Single(Instant, Instant),
    Multiple,
}

impl WorkerSpan {
    fn record(&mut self, start: Instant, end: Instant) {
        *self = match self {
            Self::Absent => Self::Single(start, end),
            _ => Self::Multiple,
        };
    }

    fn publish(&self, fields: &mut Value) {
        // Never turn retries and the wait between them into continuous work.
        if let Self::Single(start, end) = self {
            let start = start.duration_since(*ORIGIN).as_nanos();
            let end = end.duration_since(*ORIGIN).as_nanos();
            if start < end && end <= u64::MAX as u128 {
                fields["worker_interval_ns"] = json!({"start": start, "end": end});
            }
        }
    }
}

#[derive(Default)]
struct Fields {
    skipped: bool,
    worker: WorkerSpan,
    values: Value,
    meter: Option<(Instant, Instant)>,
}

pub(super) struct Trace {
    logger: Logger,
    policy: Arc<Policy>,
    fields: Mutex<Fields>,
}

impl Trace {
    pub(super) fn worker(&self, start: Instant, end: Instant) {
        let mut fields = self.fields.lock().unwrap_or_else(|e| e.into_inner());
        fields.worker.record(start, end);
    }

    fn update(&self, add: impl FnOnce(&mut Value)) {
        let mut fields = self.fields.lock().unwrap_or_else(|e| e.into_inner());
        if !fields.skipped {
            add(&mut fields.values);
        }
    }

    pub(super) fn stages<'a>(&self, stages: impl Iterator<Item = (&'static str, &'a AtomicU64)>) {
        self.update(|fields| {
            for (stage, nanos) in stages {
                let n = nanos.load(Ordering::Relaxed);
                if n != 0 {
                    fields["duration_ns"][stage] = n.into();
                }
            }
        });
    }
}

// A detached blocking task holds its original trace via Timings. Only the last
// owner emits it, preserving both the HTTP deadline and actual worker time.
impl Drop for Trace {
    fn drop(&mut self) {
        let fields = self.fields.get_mut().unwrap_or_else(|e| e.into_inner());
        if !fields.skipped {
            fields.worker.publish(&mut fields.values);
            self.policy
                .metrics
                .trace_attempted
                .fetch_add(1, Ordering::Relaxed);
            self.logger
                .event("info", "quote_trace", fields.values.take());
        }
    }
}

struct RequestSpan(Arc<Trace>, Instant);

impl Drop for RequestSpan {
    fn drop(&mut self) {
        let end = Instant::now();
        let mut fields = self.0.fields.lock().unwrap_or_else(|e| e.into_inner());
        if fields.skipped {
            return;
        }
        if fields.values["outcome"] == "cancelled" {
            fields.values["error_code"] = "REQUEST_CANCELLED".into();
        }
        let meter = fields.meter;
        let duration = &mut fields.values["duration_ns"];
        duration["total"] = nanos(end.duration_since(self.1));
        // Only requests reaching the meter have a well-defined split. Use
        // the HTTP boundaries even if a detached worker outlives this span.
        if let Some((start, finish)) = meter {
            duration["pre_meter"] = nanos(start.duration_since(self.1));
            duration["post_meter"] = nanos(end.duration_since(finish));
        }
    }
}

fn nanos(elapsed: Duration) -> Value {
    (elapsed.as_nanos().min(u64::MAX as u128) as u64).into()
}

pub(super) async fn http(
    State(policy): State<Arc<Policy>>,
    request: Request,
    next: Next,
) -> Response {
    // Public callers have no permission to provide internal trace context.
    let ids = ids();
    let (request_id, span_id) = ids.split_at(32);
    let mut response = if let Some(logger) = &policy.logger {
        let span = RequestSpan(
            Arc::new(Trace {
                logger: logger.clone(),
                policy: policy.clone(),
                fields: Mutex::new(Fields {
                    skipped: false,
                    worker: WorkerSpan::Absent,
                    meter: None,
                    values: json!({"request_id":request_id, "trace_id":request_id,
                    "span_id":span_id, "outcome":"cancelled"}),
                }),
            }),
            Instant::now(),
        );
        let response = ACTIVE.scope(span.0.clone(), next.run(request)).await;
        span.0.update(|fields| {
            let status = response.status();
            fields["http_status"] = status.as_u16().into();
            if !status.is_success() && fields.get("error_code").is_none() {
                // Body extraction can fail without passing through HttpError.
                fields["error_code"] = if status == StatusCode::PAYLOAD_TOO_LARGE {
                    "PAYLOAD_TOO_LARGE".into()
                } else {
                    format!("HTTP_{}", status.as_u16()).into()
                };
            }
            // Auth and body rejections occur before the quota observation.
            if fields["outcome"] == "cancelled" {
                fields["outcome"] = match status {
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => "denied",
                    _ if status.is_client_error() => "invalid",
                    _ => "failed",
                }
                .into();
            }
        });
        response
    } else {
        next.run(request).await
    };
    if let Ok(id) = request_id.parse() {
        response.headers_mut().insert("x-request-id", id);
    }
    response
}

// Unknown failures may carry upstream or caller text. Only emit constants
// from the public error vocabulary, never a sanitized version of that text.
fn error_code(body: &Value) -> Option<&'static str> {
    let raw = body.get("error")?.as_str()?;
    [
        "UNAUTHORIZED",
        "TENANT_POLICY_DENIED",
        "RATE_LIMITED",
        "INVALID_REQUEST",
        "INVALID_REQUEST_AMOUNT_MUST_BE_STRING",
        "QUOTE_ADDRESSES_REQUIRED",
        "QUOTE_KIND_UNSUPPORTED",
        "VERIFICATION_UNSUPPORTED",
        "INVALID_HOP_LIMIT",
        "BUDGET_EXHAUSTED",
        "TRAVERSAL_BUDGET_EXHAUSTED",
        "SBF_SIMULATION_TIMEOUT",
        "QUOTE_VIEW_BUDGET_EXHAUSTED",
        "CHAIN_NOT_READY",
        "STATE_TOO_OLD",
        "STATE_CLOCK_SKEW",
        "QUOTE_HEAD_UNAVAILABLE",
        "QUOTE_EXPIRED",
        "SNAPSHOT_REORGED",
        "QUOTE_EVIDENCE_CONFLICT",
        "QUOTE_STATE_CHANGED",
        "QUOTE_CLOCK_CHANGED",
        "NO_ROUTE",
        "INDEPENDENT_SIMULATION_UNAVAILABLE",
        "SIMULATION_FAILED",
        "EXECUTION_SELECTION_HASH_MISMATCH",
        "EXECUTION_ADAPTER_UNSUPPORTED",
        "INPUT_CONSERVATION",
        "EXACT_OUT_TARGET_NOT_CONSERVED",
        "SBF_AMOUNT_MISMATCH",
        "PREPARATION_SIMULATION_AMOUNT_MISMATCH",
    ]
    .into_iter()
    .find(|code| *code == raw)
}

pub(super) fn record_error(body: &Value) {
    let _ = ACTIVE.try_with(|trace| {
        if let Some(code) = error_code(body) {
            trace.update(|fields| fields["error_code"] = code.into());
        }
    });
}

pub(super) fn view_attempt() {
    let _ = ACTIVE.try_with(|trace| {
        trace.update(|fields| {
            fields["view_attempts"] = (fields["view_attempts"].as_u64().unwrap_or(0) + 1).into();
        });
    });
}

pub(super) fn outcome(mode: &'static str, result: &'static str, start: Instant, end: Instant) {
    let _ = ACTIVE.try_with(|trace| {
        let mut fields = trace.fields.lock().unwrap_or_else(|e| e.into_inner());
        if !fields.skipped {
            fields.meter = Some((start, end));
            fields.values["verification"] = mode.into();
            fields.values["outcome"] = result.into();
            fields.values["metered_duration_ns"] = nanos(end.duration_since(start));
        }
    });
}

fn snapshot_trace_id(chain: &str, block: &str) -> String {
    let digest = Sha256::new()
        .chain_update(chain)
        .chain_update(b"\n")
        .chain_update(block)
        .finalize();
    hex::encode(&digest[..16])
}

// Called at the same point as the cache/single-flight identity, including
// subscribers. A refresh replaces the whole binding with the current one.
pub(super) fn bind(view: &QuoteView, digest: &str, out: bool, estimate: bool) {
    let _ = ACTIVE.try_with(|trace| {
        trace.update(|fields| {
            let block = &view.reference.block;
            fields["snapshot_trace_id"] = snapshot_trace_id(&block.chain_key, &block.hash).into();
            fields["snapshot_ref"] = json!(view.reference);
            fields["quote_view_id"] = json!(view.view_id);
            fields["graph_version"] = view.graph_version.into();
            fields["requestHash"] = digest.into();
            fields["estimate"] = estimate.into();
            let (kind, engine, search) = if out {
                (
                    "EXACT_OUT",
                    xone_execution_plan::exact_out::ENGINE,
                    xone_routing::exact_out::SEARCH_STRATEGY,
                )
            } else {
                (
                    "EXACT_IN",
                    crate::EXACT_IN_ENGINE,
                    xone_routing::EXACT_IN_SEARCH_STRATEGY,
                )
            };
            fields["kind"] = kind.into();
            fields["engine_version"] = engine.into();
            fields["search_version"] = search.into();
        })
    });
}

fn enrich(fields: &mut Value, response: &Value) {
    let quality = &response["quality"];
    if let Some(count) = quality["candidateSearch"]["retainedPaths"].as_u64() {
        fields["candidate_count"] = count.into();
    }
    if let Some(limit) = response["searchPolicyLimits"]["quoteTimeoutMs"].as_u64() {
        fields["budget_ms"] = limit.into();
    }
    if let Some(exhausted) = quality["budgetExhausted"].as_bool() {
        fields["budget_exhausted"] = exhausted.into();
    }
    for (key, value) in [
        ("quote_id", &response["quoteId"]),
        ("evidenceId", &response["verification"]["evidenceId"]),
        ("search_policy_hash", &response["searchPolicyHash"]),
    ] {
        if let Some(s) = value.as_str() {
            let digest = if key == "quote_id" {
                s.strip_prefix("xo-").unwrap_or(s)
            } else {
                s
            };
            if digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                fields[key] = s.into();
            }
        }
    }
    if let Some(versions) = response["protocolViewIds"].as_object() {
        // Server-generated protocol@version keys from the selected QuoteView.
        fields["adapter_versions"] = json!(versions.keys().collect::<Vec<_>>());
    }
}

pub(super) fn success(response: &Value) {
    let _ = ACTIVE.try_with(|trace| {
        let metrics = &trace.policy.metrics;
        let mut fields = trace.fields.lock().unwrap_or_else(|e| e.into_inner());
        if metrics.trace_successes.fetch_add(1, Ordering::Relaxed) % trace.policy.every == 0 {
            enrich(&mut fields.values, response);
        } else {
            fields.skipped = true;
            metrics.trace_skipped.fetch_add(1, Ordering::Relaxed);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_span_omits_retries_and_zero_duration() {
        let start = *ORIGIN + Duration::from_nanos(7);
        let end = start + Duration::from_nanos(9);
        let mut worker = WorkerSpan::default();
        let mut fields = json!({});
        worker.record(start, end);
        worker.publish(&mut fields);
        assert_eq!(fields["worker_interval_ns"], json!({"start":7,"end":16}));
        worker.record(end, end + Duration::from_nanos(5));
        let mut omitted = json!({});
        worker.publish(&mut omitted);
        WorkerSpan::Single(start, start).publish(&mut omitted);
        assert_eq!(omitted, json!({}));
    }

    #[test]
    fn known_codes_only() {
        for code in [
            "RATE_LIMITED",
            "NO_ROUTE",
            "UNAUTHORIZED",
            "BUDGET_EXHAUSTED",
        ] {
            assert_eq!(error_code(&json!({"error":code})), Some(code));
        }
        for code in ["NO_ROUTE\nsecret", "ARBITRARY_PROVIDER_TEXT", ""] {
            assert_eq!(error_code(&json!({"error":code})), None);
        }
    }

    #[test]
    fn evidence_is_a_digest_only_and_snapshot_correlation_uses_exact_bytes() {
        let digest = "a".repeat(64);
        let mut fields = json!({});
        enrich(
            &mut fields,
            &json!({
                "quoteId": format!("xo-{digest}"),
                "protocolViewIds": {"V2@1": "hidden"},
                "verification": {"evidenceId": digest, "payload":"hidden"},
                "searchPolicyHash": "hidden",
                "routes":[{"caller":"hidden"}],
            }),
        );
        assert_eq!(
            fields,
            json!({
                "quote_id": format!("xo-{digest}"),
                "adapter_versions":["V2@1"],
                "evidenceId":digest
            })
        );
        assert_eq!(
            snapshot_trace_id("evm:1", "0xabc"),
            hex::encode(&Sha256::digest(b"evm:1\n0xabc")[..16])
        );
    }
}
