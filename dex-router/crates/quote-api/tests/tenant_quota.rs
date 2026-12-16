use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_config::TenantPolicy;
use xone_domain::Snapshot;
use xone_quote_api::Api;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

const CHAIN: &str = "evm:31337";
const SOURCE: &str = "SYNTHETIC_EVM_BASELINE";

fn credential(id: &str) -> String {
    format!("explicit-tenant-policy-test-{id}")
}

fn api() -> Api {
    configured(|_| {})
}

fn configured(customize: impl FnOnce(&mut xone_config::Api)) -> Api {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = credential("operator");
    cfg.config.api.auth_token = cfg.token.clone();
    cfg.config.api.requests_per_minute = 1;
    cfg.config.api.max_body_bytes = 4096;
    cfg.config.routing.quote_ttl_ms = 60_000;
    for id in ["a", "b", "chain", "source", "in-only", "verified", "rfq"] {
        let mut policy = TenantPolicy {
            auth_token: credential(id),
            allowed_chains: vec![CHAIN.into()],
            allowed_sources: vec![SOURCE.into()],
            allowed_liquidity_sources: vec!["local-amm".into()],
            allowed_modes: vec!["EXACT_IN".into(), "EXACT_OUT".into()],
            allowed_verifications: vec!["FAST".into()],
            quote_requests_per_minute: 60,
            quote_mode_requests_per_minute: None,
            simulation_requests_per_minute: 30,
        };
        match id {
            "a" => {
                policy.quote_requests_per_minute = 1;
                policy.simulation_requests_per_minute = 1;
            }
            "chain" => policy.allowed_chains = vec!["solana:localnet".into()],
            "source" => policy.allowed_sources = vec!["OTHER_SNAPSHOT".into()],
            "in-only" => policy.allowed_modes = vec!["EXACT_IN".into()],
            "verified" => policy.allowed_verifications = vec!["VERIFIED".into()],
            "rfq" => policy.allowed_liquidity_sources = vec!["rfq".into()],
            _ => {}
        }
        cfg.config.api.tenants.insert(id.into(), policy);
    }
    customize(&mut cfg.config.api);
    let api = Api::new(cfg).unwrap();
    api.replica.install_baseline(baseline()).unwrap();
    api
}

fn baseline() -> Snapshot {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools.truncate(1);
    snapshot.pools[0].token0 = format!("0x{:040x}", 31);
    snapshot.pools[0].token1 = format!("0x{:040x}", 32);
    bound_v2_snapshot::bind(&mut snapshot);
    snapshot
}

fn quote(out: bool, unified: bool, estimate: bool) -> Value {
    let mut body = json!({
        "chainKey":CHAIN,"verification":"FAST","slippageBps":50,
        "sellToken":format!("0x{:040x}",31),"buyToken":format!("0x{:040x}",32)
    });
    body[if unified { "mode" } else { "kind" }] = if out { "EXACT_OUT" } else { "EXACT_IN" }.into();
    if out {
        body["buyAmount"] = "100".into();
        body["maxSellAmount"] = "200".into();
    } else {
        body["sellAmount"] = "100".into();
    }
    if !estimate {
        body["caller"] = format!("0x{:040x}", 51).into();
        body["recipient"] = format!("0x{:040x}", 52).into();
    }
    body
}

async fn call(api: &Api, id: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(if body.is_null() { "GET" } else { "POST" })
        .uri(path)
        .header("authorization", format!("Bearer {}", credential(id)))
        .header("content-type", "application/json")
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .unwrap();
    let response = api.handler().oneshot(req).await.unwrap();
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry = response.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!((1..=60).contains(&retry));
    } else {
        assert!(!response.headers().contains_key("retry-after"));
    }
    let bytes = to_bytes(response.into_body(), 2 << 20).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    if status == StatusCode::TOO_MANY_REQUESTS {
        assert_eq!(value["error"], "RATE_LIMITED");
    }
    (status, value)
}

async fn ok(api: &Api, id: &str, path: &str, body: Value) -> Value {
    let (status, value) = call(api, id, path, body).await;
    assert_eq!(status, StatusCode::OK, "{id} {path}: {value}");
    value
}

async fn denied(api: &Api, id: &str, path: &str, body: Value) {
    let (status, value) = call(api, id, path, body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{id} {path}: {value}");
    assert_eq!(value["error"], "TENANT_POLICY_DENIED");
}

// A pair of requests can straddle a minute reset. In that case the second
// request consumes the new window and the third must be limited.
async fn limited(api: &Api, id: &str, path: &str, body: Value, start: u64) {
    let mut status = call(api, id, path, body.clone()).await.0;
    if status != StatusCode::TOO_MANY_REQUESTS {
        assert_ne!(start / 60_000, xone_observability::now_ms() / 60_000);
        status = call(api, id, path, body).await.0;
    }
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{id} {path}");
}

fn traced_api(every: u32) -> (Api, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
    use std::sync::{Arc, Mutex};
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut api = api();
    let log = Capture::default();
    let cfg = Arc::make_mut(&mut api.config);
    cfg.config.logging.level = "info".into();
    cfg.config.logging.trace_sample_every = Some(every);
    api.logger = xone_observability::Logger::with_writer(cfg, Box::new(log.clone()));
    (api, log.0)
}

fn check_meter(trace: &Value) {
    let times = &trace["duration_ns"];
    assert_eq!(
        times["total"].as_u64().unwrap(),
        times["pre_meter"].as_u64().unwrap()
            + trace["metered_duration_ns"].as_u64().unwrap()
            + times["post_meter"].as_u64().unwrap()
    );
}

#[tokio::test]
async fn traces_link_server_requests_to_the_selected_snapshot_without_user_fields() {
    let (api, log) = traced_api(2);
    let mut ids = Vec::new();
    let mut replies = Vec::new();
    for (path, id, body) in [
        ("/v1/quote", "b", quote(false, false, false)),
        ("/v1/quotes", "b", quote(false, true, false)),
        ("/v1/quote-exact-out", "b", quote(true, false, true)),
        ("/v1/quotes", "unauthorized", quote(false, true, false)),
        ("/v1/quote", "b", json!({"unknown":"do_not_log"})),
        ("/v1/quote", "b", json!({"padding":"x".repeat(4097)})),
        ("/v1/quotes", "chain", quote(false, true, false)),
    ] {
        let req = Request::post(path)
            .header("authorization", format!("Bearer {}", credential(id)))
            .header("x-request-id", "forged")
            .header(
                "traceparent",
                "00-11111111111111111111111111111111-1111111111111111-01",
            )
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = api.handler().oneshot(req).await.unwrap();
        assert_eq!(response.status().is_success(), ids.len() < 3);
        let id = response.headers()["x-request-id"]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(id, "1".repeat(32));
        assert!(!ids.contains(&id));
        ids.push(id);
        let bytes = to_bytes(response.into_body(), 2 << 20).await.unwrap();
        if replies.len() < 3 {
            replies.push(serde_json::from_slice::<Value>(&bytes).unwrap());
        }
    }
    api.logger.flush();
    let data = log.lock().unwrap();
    let traces = std::str::from_utf8(&data)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "quote_trace")
        .map(|event| event["fields"].clone())
        .collect::<Vec<_>>();
    assert_eq!(traces.len(), 6);
    let get = |i: usize| traces.iter().find(|v| v["request_id"] == ids[i]).unwrap();
    assert_eq!(get(0)["requestHash"], replies[0]["requestHash"]);
    assert_eq!(get(0)["quote_id"], replies[0]["quoteId"]);
    assert_eq!(get(0)["snapshot_ref"], replies[0]["snapshotRef"]);
    assert_eq!(get(0)["trace_id"], ids[0]);
    assert!(get(0)["duration_ns"]["search"].is_number());
    assert!(get(0)["adapter_versions"].as_array().unwrap().len() > 0);
    assert!(!traces.iter().any(|v| v["request_id"] == ids[1]));
    assert_eq!(get(2)["estimate"], true);
    assert_eq!(get(2)["kind"], "EXACT_OUT");
    assert_eq!(get(2)["snapshot_trace_id"], get(0)["snapshot_trace_id"]);
    assert_eq!(get(3)["outcome"], "denied");
    assert_eq!(get(3)["error_code"], "UNAUTHORIZED");
    assert_eq!(get(4)["outcome"], "invalid");
    assert_eq!(
        get(4)["error_code"],
        "INVALID_REQUEST_AMOUNT_MUST_BE_STRING"
    );
    assert_eq!(get(5)["error_code"], "PAYLOAD_TOO_LARGE");
    assert_eq!(get(6)["error_code"], "TENANT_POLICY_DENIED");
    for index in [0, 2, 4, 6] {
        check_meter(get(index));
    }
    assert!(get(5)["duration_ns"].get("pre_meter").is_none());
    assert!(get(0).get("error_code").is_none());
    for forbidden in [
        "do_not_log",
        "forged",
        &credential("b"),
        &format!("0x{:040x}", 51),
    ] {
        assert!(!json!(traces).to_string().contains(forbidden));
    }
}

async fn metrics(api: &Api) -> String {
    let response = api
        .handler()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    String::from_utf8(
        to_bytes(response.into_body(), 2 << 20)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

#[tokio::test]
async fn owner_head_timing_is_trace_only_and_rechecked_for_cached_quotes() {
    let (mut api, log) = traced_api(1);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::sync::Arc::make_mut(&mut api.config).config.journal.source_urls = vec![url];
    let owner = axum::Router::new().route(
        "/internal/chains/evm:31337/quote-head",
        axum::routing::get(|| async {
            let bank = baseline().reference;
            axum::Json(json!({
                "snapshotRef": bank,
                "observedHead": bank.block,
                "observedAtMs": xone_observability::now_ms(),
            }))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    let mut plan = quote(false, false, false);
    plan["statePolicy"] = json!({"consistency":"HEAD","maxAgeBlocks":0});
    let original = ok(&api, "b", "/v1/quote", plan.clone()).await;
    let cached = ok(&api, "b", "/v1/quote", plan.clone()).await;
    assert_eq!(original["quoteId"], cached["quoteId"]);
    let mut estimate = quote(true, false, true);
    estimate["statePolicy"] = plan["statePolicy"].clone();
    ok(&api, "b", "/v1/quote-exact-out", estimate).await;
    server.abort();
    let _ = server.await;
    let (status, body) = call(&api, "b", "/v1/quote", plan).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"], "QUOTE_HEAD_UNAVAILABLE");
    assert!(!metrics(&api).await.contains("stage=\"owner_head\""));
    api.logger.flush();
    let traces = std::str::from_utf8(&log.lock().unwrap())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "quote_trace")
        .collect::<Vec<_>>();
    assert_eq!(traces.len(), 4);
    for event in traces {
        let trace = &event["fields"];
        check_meter(trace);
        let elapsed = trace["duration_ns"]["owner_head"].as_u64().unwrap();
        assert!(elapsed > 0 && elapsed <= trace["metered_duration_ns"].as_u64().unwrap());
    }
}

#[tokio::test]
async fn stage_counts_follow_work_not_fast_cache_hits() {
    let (api, log) = traced_api(1);
    for out in [false, true] {
        let uri = if out {
            "/v1/quote-exact-out"
        } else {
            "/v1/quote"
        };
        let original = ok(&api, "b", uri, quote(out, false, false)).await;
        let cached = ok(&api, "b", "/v1/quotes", quote(out, true, false)).await;
        assert_eq!(original["quoteId"], cached["quoteId"]);
    }
    api.logger.flush();
    let traces = std::str::from_utf8(&log.lock().unwrap())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|event| event["event"] == "quote_trace")
        .map(|event| event["fields"].clone())
        .collect::<Vec<_>>();
    assert_eq!(traces.len(), 4);
    let mut prior_end = 0;
    for pair in traces.chunks_exact(2) {
        assert_eq!(pair[0]["quote_id"], pair[1]["quote_id"]);
        for (index, trace) in pair.iter().enumerate() {
            check_meter(trace);
            assert_eq!(trace["view_attempts"], 1);
            assert_eq!(trace["candidate_count"], 1);
            assert_eq!(trace["budget_ms"], api.config.config.api.quote_timeout_ms);
            assert!(trace["budget_exhausted"].is_boolean());
            let times = &trace["duration_ns"];
            if index == 0 {
                let interval = &trace["worker_interval_ns"];
                let start = interval["start"].as_u64().unwrap();
                let end = interval["end"].as_u64().unwrap();
                assert!(prior_end <= start && start < end);
                assert_eq!(times["worker"], end - start);
                prior_end = end;
            } else {
                assert!(trace.get("worker_interval_ns").is_none());
            }
            assert!(times.get("owner_head").is_none());
            for stage in ["view", "admission", "cache_lookup", "binding", "final_checks"] {
                assert!(times[stage].as_u64().unwrap() > 0);
            }
            for stage in ["prepare", "queue", "worker", "resume", "response", "cache_lock", "publish"] {
                assert_eq!(times[stage].as_u64().is_some_and(|ns| ns > 0), index == 0);
            }
        }
    }
    let text = metrics(&api).await;
    assert!(!text.contains("stage=\"worker\""));
    let key = format!("chain={CHAIN:?},verification=\"FAST\"");
    for stage in ["queue", "search", "allocation", "math"] {
        assert!(text.contains(&format!(
            "xone_quote_stage_duration_seconds_count{{verification=\"FAST\",stage=\"{stage}\"}} 2\n"
        )));
        assert!(text.contains(&format!(
            "xone_quote_chain_stage_duration_seconds_count{{{key},stage=\"{stage}\"}} 2\n"
        )));
    }
    for kind in ["EXACT_IN", "EXACT_OUT"] {
        assert!(text.contains(&format!(
            "xone_quote_chain_quality_responses_total{{{key},kind={kind:?}}} 2\n"
        )));
    }
    assert!(text.contains("xone_quote_mode_duration_seconds_count{verification=\"FAST\"} 4\n"));
    assert!(text.contains(&format!(
        "xone_quote_chain_mode_duration_seconds_count{{{key}}} 4\n"
    )));
}

#[tokio::test]
async fn chain_mode_histograms_partition_authenticated_requests_without_user_labels() {
    const OTHER: &str = "evm:31338";
    let mut cfg = api().config.as_ref().clone();
    let mut second = cfg.config.chains[0].clone();
    second.key = OTHER.into();
    cfg.config.chains.push(second);
    let policy = cfg.config.api.tenants.get_mut("b").unwrap();
    policy.allowed_chains.push(OTHER.into());
    policy.allowed_verifications.push("VERIFIED".into());
    let api = Api::new(cfg).unwrap();
    for chain in [CHAIN, OTHER] {
        let mut snapshot = baseline();
        snapshot.reference.block.chain_key = chain.into();
        snapshot.pools[0].chain_key = chain.into();
        bound_v2_snapshot::bind(&mut snapshot);
        api.replica.install_baseline(snapshot).unwrap();
    }
    let path = "/v1/quotes";
    let mut body = quote(false, true, false);
    let (status, _) = call(&api, "unauthorized", path, body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    ok(&api, "b", path, body.clone()).await;
    body["chainKey"] = OTHER.into();
    ok(&api, "b", path, body.clone()).await;
    denied(&api, "a", path, body.clone()).await;
    let mut verified = body.clone();
    verified["verification"] = "VERIFIED".into();
    let (_, error) = call(&api, "b", path, verified).await;
    assert_eq!(error["error"], "INDEPENDENT_SIMULATION_UNAVAILABLE");
    for chain in ["evm:900001", "evm:900002\",user_label=\"secret"] {
        body["chainKey"] = chain.into();
        denied(&api, "b", path, body.clone()).await;
    }
    let text = metrics(&api).await;
    assert!(!text.contains("evm:90000"));
    assert!(!text.contains("user_label"));
    for (chain, mode, count, success, denied, verification) in [
        (CHAIN, "FAST", 1, 1, 0, 0),
        (OTHER, "FAST", 2, 1, 1, 0),
        ("__other__", "FAST", 2, 0, 2, 0),
        (OTHER, "VERIFIED", 1, 0, 0, 1),
    ] {
        let key = format!("chain={chain:?},verification={mode:?}");
        for (name, extra, expected) in [
            ("mode_requests_total", "", count),
            ("mode_duration_seconds_count", "", count),
            ("mode_duration_seconds_bucket", ",le=\"+Inf\"", count),
            ("mode_results_total", ",result=\"success\"", success),
            ("mode_results_total", ",result=\"denied\"", denied),
            (
                "mode_results_total",
                ",result=\"verification\"",
                verification,
            ),
            ("quality_responses_total", ",kind=\"EXACT_IN\"", success),
        ] {
            let sample = format!("xone_quote_chain_{name}{{{key}{extra}}} {expected}");
            assert_eq!(
                text.lines().filter(|line| *line == sample).count(),
                1,
                "{sample}"
            );
        }
    }
    for (mode, expected) in [("FAST", 5), ("VERIFIED", 1)] {
        for name in ["mode_requests_total", "mode_duration_seconds_count"] {
            assert!(text.contains(&format!(
                "xone_quote_{name}{{verification={mode:?}}} {expected}\n"
            )));
        }
    }
    assert!(text.contains("xone_quote_quality_responses_total{kind=\"EXACT_IN\"} 2\n"));
}

#[tokio::test]
async fn split_limits_isolate_verification_modes_across_all_quote_routes() {
    for process in [false, true] {
        let api = configured(|cfg| {
            let limits = xone_config::QuoteModeLimits {
                fast: 1,
                verified: 1,
            };
            cfg.requests_per_minute = 10;
            let tenant = cfg.tenants.get_mut("b").unwrap();
            tenant.allowed_verifications.push("VERIFIED".into());
            if process {
                cfg.quote_mode_requests_per_minute = Some(limits);
            } else {
                tenant.quote_mode_requests_per_minute = Some(limits);
            }
        });
        let start = xone_observability::now_ms();
        let other = if process { "operator" } else { "b" };
        ok(&api, "b", "/v1/quote", quote(false, false, true)).await;
        limited(&api, other, "/v1/quotes", quote(false, true, false), start).await;
        let mut verified = quote(true, false, false);
        verified["verification"] = "VERIFIED".into();
        let start = xone_observability::now_ms();
        let (_, error) = call(&api, "b", "/v1/quote-exact-out", verified).await;
        assert_eq!(error["error"], "INDEPENDENT_SIMULATION_UNAVAILABLE");
        let mut unified = quote(false, true, false);
        unified["verification"] = "VERIFIED".into();
        limited(&api, other, "/v1/quotes", unified, start).await;
        if !process {
            ok(&api, "operator", "/v1/quotes", quote(false, true, false)).await;
        }
        let (status, _) = call(&api, "b", "/v1/quotes", json!({})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let text = metrics(&api).await;
        for (mode, result) in [
            ("FAST", "rate_limited"),
            ("VERIFIED", "rate_limited"),
            ("INVALID", "invalid"),
        ] {
            assert!(text.lines().any(|line| line
                == format!(
                "xone_quote_mode_results_total{{verification=\"{mode}\",result=\"{result}\"}} 1"
            )));
            let chain = if mode == "INVALID" {
                "__other__"
            } else {
                CHAIN
            };
            assert!(text.contains(&format!(
                "xone_quote_chain_mode_results_total{{chain={chain:?},verification={mode:?},result={result:?}}} 1\n"
            )));
        }
        assert!(text.contains(
            "xone_quote_mode_results_total{verification=\"VERIFIED\",result=\"success\"} 0\n"
        ));
        assert!(
            text.contains("xone_quote_mode_duration_seconds_count{verification=\"INVALID\"} 1\n")
        );
        let count = |counter: &std::sync::atomic::AtomicU64| {
            counter.load(std::sync::atomic::Ordering::Relaxed)
        };
        assert_eq!(
            count(&api.metrics.requests),
            count(&api.metrics.failed) + count(&api.metrics.succeeded)
        );
    }
}

#[tokio::test]
async fn simulation_quote_and_internal_windows_are_independent_per_principal() {
    let api = api();
    let req = quote(false, true, false);
    let q = ok(&api, "b", "/v1/quotes", req.clone()).await;
    let simulate = format!("/v1/quotes/{}/simulate", q["quoteId"].as_str().unwrap());
    let oversized = json!({"ignored":"x".repeat(8192)});
    let invalid = call(&api, "invalid", &simulate, oversized.clone()).await;
    assert_eq!(invalid.0, StatusCode::UNAUTHORIZED);
    denied(&api, "b", "/internal/config", Value::Null).await;
    for id in ["a", "operator"] {
        let start = xone_observability::now_ms();
        let (_, error) = call(&api, id, &simulate, json!({})).await;
        assert_eq!(error["error"], "INDEPENDENT_SIMULATION_UNAVAILABLE");
        // The rate limit must win over the body size check.
        limited(&api, id, &simulate, oversized.clone(), start).await;
        let start = xone_observability::now_ms();
        ok(&api, id, "/v1/quotes", req.clone()).await;
        limited(&api, id, "/v1/quote", quote(false, false, false), start).await;
    }
    let start = xone_observability::now_ms();
    ok(&api, "operator", "/internal/config", Value::Null).await;
    limited(&api, "operator", "/internal/config", Value::Null, start).await;
    ok(&api, "b", "/v1/quotes", req).await;
    let (_, error) = call(&api, "b", &simulate, json!({})).await;
    assert_eq!(error["error"], "INDEPENDENT_SIMULATION_UNAVAILABLE");
}

#[tokio::test]
async fn cached_plans_and_estimates_cannot_bypass_chain_source_mode_or_verification() {
    let api = api();
    for out in [false, true] {
        let path = if out {
            "/v1/quote-exact-out"
        } else {
            "/v1/quote"
        };
        let req = quote(out, true, false);
        let q = ok(&api, "b", "/v1/quotes", req.clone()).await;
        let legacy = quote(out, false, false);
        let cached = ok(&api, "b", path, legacy.clone()).await;
        assert_eq!(cached["quoteId"], q["quoteId"]);
        let estimate = quote(out, false, true);
        assert_eq!(
            ok(&api, "b", path, estimate.clone()).await["estimateOnly"],
            true
        );
        let id = q["quoteId"].as_str().unwrap();
        // A caller entitled to the quote still cannot submit a signed wire.
        denied(
            &api,
            "b",
            &format!("/v1/quotes/{id}/build"),
            json!({
                "checkV3LocalSimulation":true,
                "checkV3Signed":{"buildHash":"a".repeat(64),
                    "transactionHash":format!("0x{}", "b".repeat(64)), "signedTransaction":"0x02"}
            }),
        )
        .await;
        for tenant in ["chain", "source", "verified", "rfq", "in-only"] {
            if tenant == "in-only" && !out {
                ok(&api, tenant, path, legacy.clone()).await;
                continue;
            }
            denied(&api, tenant, path, legacy.clone()).await;
            denied(&api, tenant, path, estimate.clone()).await;
            denied(&api, tenant, "/v1/quotes", req.clone()).await;
            for operation in ["build", "simulate"] {
                denied(
                    &api,
                    tenant,
                    &format!("/v1/quotes/{id}/{operation}"),
                    json!({}),
                )
                .await;
            }
        }
        let mut verified = req.clone();
        verified["verification"] = "VERIFIED".into();
        denied(&api, "b", "/v1/quotes", verified).await;
        let mut mixed = req;
        mixed["constraints"] = json!({"maxHops":3,"allowSources":["local-amm","rfq"]});
        denied(&api, "b", "/v1/quotes", mixed).await;
    }
}

#[tokio::test]
async fn same_height_checkpoint_requires_both_cached_and_current_sources() {
    let api = api();
    let request = quote(false, true, false);
    let q = ok(&api, "b", "/v1/quotes", request.clone()).await;
    let mut changed = baseline();
    changed.source = "OTHER_SNAPSHOT".into();
    api.replica.restore_owner_checkpoint(changed).unwrap();
    denied(&api, "b", "/v1/quotes", request).await;
    // "b" can use the original source only, "source" the replacement only.
    for id in ["b", "source"] {
        for operation in ["build", "simulate"] {
            let path = format!("/v1/quotes/{}/{operation}", q["quoteId"].as_str().unwrap());
            denied(&api, id, &path, json!({})).await;
        }
    }
}

#[tokio::test]
async fn unavailable_chain_watermark_is_only_visible_to_authorized_sources() {
    let api = api();
    let mut next = baseline();
    let published = next.reference.block.hash.clone();
    next.reference.canonical_epoch += 1;
    next.reference.journal_seq += 1;
    api.replica
        .apply(xone_domain::Record {
            kind: "REORG_BEGIN".into(),
            record_id: xone_domain::hash(&next.reference).unwrap(),
            payload_hash: xone_domain::hash(&next.pools).unwrap(),
            reference: next.reference,
            pools: next.pools,
            normalized_facts: None,
        })
        .unwrap();
    assert!(api.replica.reorg_pending(CHAIN).unwrap());
    for (out, path) in [(false, "/v1/quote"), (true, "/v1/quote-exact-out")] {
        for (endpoint, body) in [
            (path, quote(out, false, true)),
            (path, quote(out, false, false)),
            ("/v1/quotes", quote(out, true, false)),
        ] {
            let (status, value) = call(&api, "b", endpoint, body.clone()).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{value}");
            assert_eq!(value["error"], "CHAIN_NOT_READY");
            assert_eq!(value["stateWatermark"]["blockHash"], published);
            let (status, value) = call(&api, "source", endpoint, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
            assert_eq!(value, json!({"error":"TENANT_POLICY_DENIED"}));
        }
    }
}

#[tokio::test]
async fn options_hide_restricted_modes_and_execution_endpoints() {
    let api = api();
    let options = ok(&api, "in-only", "/v1/quote-options", Value::Null).await;
    let pool = &options["chains"][0]["pools"][0];
    assert_eq!(pool["quoteModes"], json!(["EXACT_IN"]));
    let directions = pool["directions"].as_array().unwrap();
    assert!(!directions.is_empty());
    for direction in directions {
        assert_eq!(direction["quoteModes"], json!(["EXACT_IN"]));
    }
    let execution = &pool["execution"];
    assert_eq!(execution["quote"], true);
    for field in [
        "evmPreparation",
        "preparation",
        "unsignedPlan",
        "rpcSimulation",
        "walletSubmission",
        "receiptTracking",
        "independentLocalSimulation",
    ] {
        assert_eq!(execution[field], false, "{field}");
    }
    assert!(execution["evmPreparationEndpoint"].is_null());
    let q = ok(&api, "in-only", "/v1/quotes", quote(false, true, false)).await;
    let id = q["quoteId"].as_str().unwrap();
    denied(
        &api,
        "in-only",
        &format!("/v1/quotes/{id}/prepare-evm"),
        json!({}),
    )
    .await;
    for action in ["verify-signature", "verify-evm", "submit"] {
        denied(
            &api,
            "in-only",
            &format!("/v1/quotes/{id}/preparations/unused/{action}"),
            json!({"signedTransaction":"","evidenceHash":""}),
        )
        .await;
    }
}

#[tokio::test]
async fn discovery_filters_snapshot_sources_and_does_not_reveal_unqualified_pools() {
    let api = api();
    for endpoint in ["/v1/chains", "/v1/quote-options"] {
        let allowed = ok(&api, "b", endpoint, Value::Null).await;
        let chains = allowed["chains"].as_array().unwrap();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0]["chainKey"], CHAIN);
        for id in ["source", "chain"] {
            let restricted = ok(&api, id, endpoint, Value::Null).await;
            assert_eq!(restricted["chains"], json!([]));
        }
    }
    let pool = format!("/v1/pools/0x{:040x}", 1);
    let qualified = format!("{pool}?chainKey={CHAIN}");
    for path in [&pool, &qualified] {
        assert_eq!(ok(&api, "b", path, Value::Null).await["chainKey"], CHAIN);
    }
    for id in ["source", "chain"] {
        denied(&api, id, &qualified, Value::Null).await;
        let (status, value) = call(&api, id, &pool, Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(value["error"], "POOL_NOT_FOUND");
    }
    let start = xone_observability::now_ms();
    ok(&api, "a", "/v1/chains", Value::Null).await;
    limited(&api, "a", "/v1/quote-options", Value::Null, start).await;
}
