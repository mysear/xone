//! Quote request validation over the same complete V2 bank as exact_out.rs.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, Snapshot};
use xone_quote_api::Api;

#[path = "support/quote_cache.rs"]
mod quote_cache;

const INVALID: &str = "INVALID_REQUEST";
const NOT_CANONICAL: &str = "POOL_ADDRESS_NOT_CANONICAL";
const UNIFIED: &str = "/v1/quotes";
const PAYER: &str = "9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso";

#[tokio::test]
async fn estimates_validate_tokens_without_requiring_funders() {
    let f = data();
    let api = api(&source(&f));
    for (path, mut body) in both_modes(&f) {
        body.as_object_mut().unwrap().remove("caller");
        body.as_object_mut().unwrap().remove("recipient");
        for key in ["sellToken", "buyToken"] {
            let mut malformed = body.clone();
            malformed[key] = json!("0xzz");
            assert_eq!(post(&api, path, malformed).await, bad(NOT_CANONICAL));
        }
        let mut verified = body.clone();
        verified["verification"] = json!("VERIFIED");
        assert_eq!(
            post(&api, path, verified).await,
            bad("QUOTE_ADDRESSES_REQUIRED")
        );
        let (status, quote) = post(&api, path, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(quote["estimateOnly"], true);
        assert_eq!(quote["kind"], body["kind"]);
        assert_eq!(quote["verification"]["reason"], "AMOUNT_ESTIMATE");
        for key in ["quoteId", "executionBinding", "executionBindingHash"] {
            assert!(quote.get(key).is_none(), "{key}");
        }
    }
}

#[tokio::test]
async fn decode_errors_are_specific_to_the_legacy_amount_fields() {
    let f = data();
    for (legacy, request) in both_modes(&f) {
        let api = api(&source(&f));
        for (path, base) in [(legacy, request.clone()), (UNIFIED, unified(request))] {
            let kind = if path == UNIFIED { "mode" } else { "kind" };
            for (key, value) in [
                ("slippageBps", json!(-1)),
                ("slippageBps", json!(65536)),
                ("verification", json!([])),
                ("constraints", json!("invalid")),
                ("constraints", json!([])),
                ("constraints", json!({"maxHops": "invalid"})),
                (kind, json!("UNKNOWN")),
                (kind, json!(12)),
            ] {
                let mut body = base.clone();
                body[key] = value;
                assert_eq!(post(&api, path, body).await, bad(INVALID), "{path} {key}");
            }
            let amounts: &[&str] = if base.get("sellAmount").is_some() {
                &["sellAmount"]
            } else {
                &["buyAmount", "maxSellAmount"]
            };
            let type_error = if path == UNIFIED {
                INVALID
            } else {
                "INVALID_REQUEST_AMOUNT_MUST_BE_STRING"
            };
            for &key in amounts {
                for value in [json!(123), json!(false), Value::Null, json!([]), json!({})] {
                    let mut body = base.clone();
                    body[key] = value;
                    assert_eq!(
                        post(&api, path, body).await,
                        bad(type_error),
                        "{path} {key}"
                    );
                }
                for value in ["01", "-1", "not a number"] {
                    let mut body = base.clone();
                    body[key] = json!(value);
                    assert_eq!(post(&api, path, body).await, bad(INVALID), "{path} {key}");
                }
            }
            let wire = base.to_string();
            for &key in amounts
                .iter()
                .chain([kind, "verification", "slippageBps"].iter())
            {
                let mut body = base.clone();
                body.as_object_mut().unwrap().remove(key);
                assert_eq!(
                    post(&api, path, body).await,
                    bad(INVALID),
                    "{path} missing {key}"
                );
                let duplicate = wire.replacen('{', &format!(r#"{{"{key}":{},"#, base[key]), 1);
                assert_eq!(
                    post_raw(&api, path, duplicate).await,
                    bad(INVALID),
                    "{path} duplicate {key}"
                );
            }
            let mut numeric = base.clone();
            numeric[amounts[0]] = json!(123);
            for broken in [
                format!("{numeric} trailing"),
                wire[..wire.len() - 1].to_owned(),
                "[".to_owned(),
            ] {
                assert_eq!(post_raw(&api, path, broken).await, bad(INVALID), "{path}");
            }
        }
        assert_no_work(&api).await;
    }
}

fn bad(code: &str) -> (StatusCode, Value) {
    (StatusCode::BAD_REQUEST, json!({"error": code}))
}

// Preserve valid values for every other field, including the u64 amount limit.
fn solana(mut body: Value) -> Value {
    body["chainKey"] = json!("solana:localnet");
    body["caller"] = json!(PAYER);
    body["recipient"] = json!("4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE");
    body["sellToken"] = json!(xone_domain::pump::NATIVE_SOL);
    body["buyToken"] = json!("So11111111111111111111111111111111111111112");
    for field in ["sellAmount", "buyAmount", "maxSellAmount"] {
        if body.get(field).is_some() {
            body[field] = json!("1000");
        }
    }
    body
}

async fn assert_no_work(api: &Api) {
    let request = Request::get("/metrics").body(Body::empty()).unwrap();
    let response = api.handler().oneshot(request).await.unwrap();
    let bytes = to_bytes(response.into_body(), 4 << 20).await.unwrap();
    let metrics = std::str::from_utf8(&bytes).unwrap();
    for mode in ["FAST", "VERIFIED", "INVALID"] {
        let expected = format!(
            "xone_quote_stage_duration_seconds_count{{verification=\"{mode}\",stage=\"search\"}} 0"
        );
        assert!(metrics.lines().any(|line| line == expected), "{expected}");
    }
    for expected in [
        "xone_quote_estimate_started_total 0",
        "xone_quote_success_total 0",
    ] {
        assert!(metrics.lines().any(|line| line == expected), "{expected}");
    }
}

#[tokio::test]
async fn invalid_addresses_never_reach_search() {
    let f = data();
    for (legacy, request) in both_modes(&f) {
        let api = api(&source(&f));
        for (path, base) in [(legacy, request.clone()), (UNIFIED, unified(request))] {
            for key in ["sellToken", "buyToken", "caller", "recipient"] {
                let token = matches!(key, "sellToken" | "buyToken");
                let evm = base[key].as_str().unwrap();
                let format_error = if token || path == "/v1/quote-exact-out" {
                    NOT_CANONICAL
                } else {
                    INVALID
                };
                let empty_error = if token {
                    NOT_CANONICAL
                } else if path == UNIFIED {
                    "QUOTE_ADDRESSES_REQUIRED"
                } else {
                    INVALID
                };
                let non_hex = format!("0x{}g", &evm[2..41]);
                for (value, error) in [
                    ("", empty_error),
                    (non_hex.as_str(), format_error),
                    (&evm[..41], format_error),
                    (&evm[2..], format_error),
                    (PAYER, format_error),
                ] {
                    let mut body = base.clone();
                    body[key] = json!(value);
                    assert_eq!(
                        post(&api, path, body).await,
                        bad(error),
                        "{path} {key} {value}"
                    );
                }
                let mut other_chain = solana(base.clone());
                other_chain[key] = json!(evm);
                let sol_error = if token {
                    "SOLANA_PUBKEY_IDENTITY"
                } else {
                    INVALID
                };
                assert_eq!(
                    post(&api, path, other_chain).await,
                    bad(sol_error),
                    "{path} {key} Solana"
                );

                if token || path != "/v1/quote" {
                    let mut body = base.clone();
                    body[key] = json!(format!("0x{}", evm[2..].to_ascii_uppercase()));
                    assert_eq!(
                        post(&api, path, body).await,
                        bad(format_error),
                        "{path} {key} uppercase"
                    );
                }
                if !token {
                    let mut body = base.clone();
                    body[key] = json!(xone_domain::singleton::ZERO_ADDRESS);
                    assert_eq!(
                        post(&api, path, body).await,
                        bad(INVALID),
                        "{path} {key} zero"
                    );
                }
                let mut verified = base.clone();
                verified["verification"] = json!("VERIFIED");
                verified[key] = json!("0xzz");
                assert_eq!(
                    post(&api, path, verified).await,
                    bad(format_error),
                    "{path} {key} VERIFIED"
                );
            }
        }
        assert_no_work(&api).await;
    }
}

#[tokio::test]
async fn zero_tokens_and_native_sol_pass_address_validation() {
    let f = data();
    let api = api(&source(&f));
    for (legacy, request) in both_modes(&f) {
        for (path, base) in [(legacy, request.clone()), (UNIFIED, unified(request))] {
            for key in ["sellToken", "buyToken"] {
                let mut body = base.clone();
                body[key] = json!(xone_domain::singleton::ZERO_ADDRESS);
                // This V2 bank has no pool using the zero address.
                let (status, response) = post(&api, path, body).await;
                assert_eq!(
                    (status, &response["error"]),
                    (StatusCode::NOT_FOUND, &json!("NO_ROUTE")),
                    "{path} {key}: {response}"
                );
            }
            // No Solana bank installed: a valid native SOL request reaches readiness.
            let (status, response) = post(&api, path, solana(base)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path} {response}");
            assert_eq!(response["error"], "CHAIN_NOT_READY", "{path}");
        }
    }
}

fn data() -> Value {
    serde_json::from_str(include_str!("../../../test/contracts/v2-exact-out.json")).unwrap()
}
fn source(f: &Value) -> Snapshot {
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    s.pools = serde_json::from_value(f["grid"]["pools"].clone()).unwrap();
    let clock = s.pools[0].v2.as_ref().unwrap().swap.as_ref().unwrap();
    s.reference.block.number_or_slot = clock.bank_block_number;
    s.reference.block.hash = clock.bank_block_hash.clone();
    s.reference.block.timestamp_ms = clock.bank_unix_timestamp * 1000;
    s.reference.block.parent_hash = f["cases"][0]["source"]["header"]["parent_hash"]
        .as_str()
        .unwrap()
        .into();
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    let mut adapters = s
        .pools
        .iter()
        .map(|p| p.adapter_version.clone())
        .collect::<Vec<_>>();
    adapters.sort();
    adapters.dedup();
    s.reference.adapter_set_hash = hash(&adapters).unwrap();
    s
}
fn api(s: &Snapshot) -> Api {
    let mut c = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    c.token = "exact-output-http-regression-credential".into();
    c.config.routing.max_state_age_ms = 315_360_000_000;
    c.config.routing.max_hops = 3;
    c.config.routing.max_splits = 3;
    c.config.routing.route_activation_cost = "0".parse().unwrap();
    c.config.routing.split_parts = 4;
    c.config.routing.max_expansions = 10000;
    c.config.routing.max_candidates = 10;
    // Cover all 39 reference plans and allow bounded integer refinements.
    // Keep debug builds deterministic without racing a five-second cache TTL.
    c.config.routing.max_allocation_evaluations = Some(128);
    c.config.api.quote_timeout_ms = 30000;
    c.config.routing.quote_ttl_ms = 60000;
    let api = Api::new(c).unwrap();
    api.replica.install_baseline(s.clone()).unwrap();
    api
}
fn request(f: &Value) -> Value {
    json!({"chainKey":"evm:31337", "kind":"EXACT_OUT", "sellToken": f["grid"]["paths"][0][0],
        "buyToken": f["grid"]["paths"][0][1], "buyAmount": f["grid"]["target_output"],
        "maxSellAmount": f["grid"]["max_input"], "caller": f["context"]["sender"],
        "recipient": f["context"]["recipient"], "slippageBps": 50, "verification":"FAST"})
}
fn both_modes(f: &Value) -> [(&'static str, Value); 2] {
    let exact_out = request(f);
    let exact_in = json!({
        "chainKey": exact_out["chainKey"], "kind": "EXACT_IN",
        "sellToken": exact_out["sellToken"], "buyToken": exact_out["buyToken"],
        "sellAmount": f["grid"]["best_required_input"], "caller": exact_out["caller"],
        "recipient": exact_out["recipient"], "slippageBps": 50, "verification": "FAST",
    });
    [("/v1/quote", exact_in), ("/v1/quote-exact-out", exact_out)]
}

fn unified(mut body: Value) -> Value {
    let mode = body.as_object_mut().unwrap().remove("kind").unwrap();
    body["mode"] = mode;
    body
}

async fn post(api: &Api, path: &str, body: Value) -> (StatusCode, Value) {
    post_raw(api, path, body.to_string()).await
}

async fn post_raw(api: &Api, path: &str, body: String) -> (StatusCode, Value) {
    let req = Request::post(path)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", api.config.token))
        .body(Body::from(body))
        .unwrap();
    let response = api.handler().oneshot(req).await.unwrap();
    let status = response.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap();
    (status, value)
}

#[tokio::test]
async fn audit_regressions() {
    let f = data();
    let api = api(&source(&f));
    let [(path, base), (out_path, out)] = both_modes(&f);
    let mut observed = Vec::new();
    for (url, mut body, key, value) in [
        (path, base.clone(), "caller", json!("invalid")),
        (
            "/v1/quotes",
            unified(base.clone()),
            "sellToken",
            json!("0xzz"),
        ),
        (path, base, "slippageBps", json!(-1)),
        (out_path, out, "verification", json!([])),
    ] {
        body[key] = value;
        let (status, result) = post(&api, url, body).await;
        eprintln!(
            "{url} {key}: {status} error={} quoteId={}",
            result["error"], result["quoteId"]
        );
        observed.push((status, result["error"].clone()));
    }
    assert_eq!(
        observed,
        vec![
            (StatusCode::BAD_REQUEST, json!("INVALID_REQUEST")),
            (StatusCode::BAD_REQUEST, json!("POOL_ADDRESS_NOT_CANONICAL")),
            (StatusCode::BAD_REQUEST, json!("INVALID_REQUEST")),
            (StatusCode::BAD_REQUEST, json!("INVALID_REQUEST")),
        ]
    );
}

#[tokio::test]
async fn legacy_address_case() {
    let f = data();
    let api = api(&source(&f));
    let [(path, base), _] = both_modes(&f);
    let (status, result) = post(&api, path, base.clone()).await;
    eprintln!(
        "control: {status} error={} quoteId={}",
        result["error"], result["quoteId"]
    );
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(result["quoteId"].is_string());
    for key in ["caller", "recipient"] {
        let upper = format!(
            "0x{}",
            base[key].as_str().unwrap()[2..].to_ascii_uppercase()
        );
        let mixed = if key == "caller" {
            "0x90F8bf6A479f320ead074411a4B0e7944Ea8c9C1"
        } else {
            "0x000000000000000000000000000000000000bEeF"
        };
        for address in [upper.as_str(), mixed] {
            let mut body = base.clone();
            body[key] = json!(address);
            let (status, quote) = post(&api, path, body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{quote}");
            assert_eq!(quote["executionBinding"][key], address);
            assert_eq!(
                quote["executionBindingHash"],
                hash(&quote["executionBinding"]).unwrap()
            );
            assert_ne!(quote["quoteId"], result["quoteId"]);
            assert_ne!(quote["requestHash"], result["requestHash"]);
            for field in ["routes", "consumedIn", "grossBuyAmount", "minBuyAmount"] {
                assert_eq!(quote[field], result[field], "{field}");
            }
            let requested = xone_observability::now_ms();
            let cached = api
                .quote(serde_json::from_value(body).unwrap())
                .await
                .unwrap();
            quote_cache::assert_cached_quote(&quote, cached, requested);
        }
    }
}
