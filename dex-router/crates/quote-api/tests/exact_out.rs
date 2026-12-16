//! ExactOut and unified quote HTTP contracts over original-program banks.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use num_bigint::BigUint;
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, Gap, Snapshot};
use xone_execution_plan::exact_out::{verify, ExactOutPlan};
use xone_quote_api::Api;

#[path = "support/quote_cache.rs"]
mod quote_cache;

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
    api_with_cost(s, "0")
}
fn api_with_cost(s: &Snapshot, cost: &str) -> Api {
    let api = Api::new(config_with_cost(cost)).unwrap();
    api.replica.install_baseline(s.clone()).unwrap();
    api
}
fn config_with_cost(cost: &str) -> xone_config::ConfigSnapshot {
    let mut c = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    c.token = "exact-output-http-regression-credential".into();
    c.config.routing.max_state_age_ms = 315_360_000_000;
    c.config.routing.max_hops = 3;
    c.config.routing.max_splits = 3;
    c.config.routing.route_activation_cost = cost.parse().unwrap();
    c.config.routing.split_parts = 4;
    c.config.routing.max_expansions = 10000;
    c.config.routing.max_candidates = 10;
    // Cover all 39 reference plans and allow bounded integer refinements.
    // Keep debug builds deterministic without racing a five-second cache TTL.
    c.config.routing.max_allocation_evaluations = Some(128);
    c.config.api.quote_timeout_ms = 30000;
    c.config.routing.quote_ttl_ms = 60000;
    c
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

async fn call(
    api: &Api,
    method: &str,
    url: &str,
    body: Value,
    authorized: bool,
) -> (StatusCode, Value) {
    call_raw(api, method, url, body.to_string(), authorized).await
}

async fn call_raw(
    api: &Api,
    method: &str,
    url: &str,
    body: String,
    authorized: bool,
) -> (StatusCode, Value) {
    let mut r = Request::builder()
        .method(method)
        .uri(url)
        .header("content-type", "application/json");
    if authorized {
        r = r.header("authorization", format!("Bearer {}", api.config.token));
    }
    let response = api
        .handler()
        .oneshot(r.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let code = response.status();
    let value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap();
    (code, value)
}

fn assert_unpriced(quote: &Value, reason: &str) {
    let net = if quote["kind"] == "EXACT_OUT" {
        "netSellAmountEstimate"
    } else {
        "netBuyAmountEstimate"
    };
    assert_eq!(quote.get(net), Some(&Value::Null));
    assert_eq!(quote.get("feeAdjustedAmount"), Some(&Value::Null));
    assert_eq!(quote["unavailableReason"], reason);
}

fn tick_word_pair() -> (xone_domain::Pool, xone_domain::Pool) {
    let corpus: Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-exact-out.json")).unwrap();
    let vector = corpus["cases"].as_array().unwrap().iter()
        .find(|case| case["name"] == "balanced" && case["protocol"] == "uniswap-v3")
        .unwrap();
    let full: xone_domain::Pool = serde_json::from_value(vector["pool"].clone()).unwrap();
    let mut limited = full.clone();
    limited.pool_id = "0x1111111111111111111111111111111111111111".into();
    // Tick zero is proven. Selling token0 needs the adjacent negative word.
    let state = limited.v3.as_mut().unwrap();
    state.tick_words.retain(|word| word.word_pos >= 0);
    state.ticks.retain(|tick| tick.tick >= 0);
    (limited, full)
}

#[tokio::test]
async fn missing_tick_word_explains_no_route_without_blocking_an_alternative() {
    let f = data();
    let (limited, full) = tick_word_pair();
    let install = |pools| {
        let mut snapshot = source(&f);
        snapshot.pools = pools;
        snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
        snapshot.reference.adapter_set_hash = hash(&[&full.adapter_version]).unwrap();
        api(&snapshot)
    };
    let missing = install(vec![limited.clone()]);
    let fallback = install(vec![limited, full.clone()]);
    for (url, mut body) in both_modes(&f) {
        body["sellToken"] = json!(full.token0);
        body["buyToken"] = json!(full.token1);
        if body["kind"] == "EXACT_IN" {
            body["sellAmount"] = json!("1000");
        } else {
            body["buyAmount"] = json!("1000");
            body["maxSellAmount"] = json!("2000");
        }
        for (path, request) in [(url, body.clone()), ("/v1/quotes", unified(body))] {
            assert_eq!(
                call(&missing, "POST", path, request.clone(), true).await,
                (StatusCode::NOT_FOUND, json!({"error":"NO_ROUTE","reason":"INSUFFICIENT_TICK_DATA"}))
            );
            let (status, response) = call(&fallback, "POST", path, request, true).await;
            assert_eq!(status, StatusCode::OK, "{response}");
        }
    }
}

#[tokio::test]
async fn unified_quotes_share_legacy_plans_but_never_downgrade_verification() {
    let f = data();
    let api = api(&source(&f));
    for (url, mut legacy) in both_modes(&f) {
        legacy["constraints"] = json!({"maxHops": 3, "allowSources": ["local-amm"]});
        legacy["slippageBps"] = json!(17);
        let mut body = unified(legacy.clone());
        let (status, quote) = call(&api, "POST", "/v1/quotes", body.clone(), true).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(quote["kind"], body["mode"]);
        assert_unpriced(&quote, "CHAIN_FEE_MODEL_NOT_IMPLEMENTED");
        assert!(quote["quoteId"].is_string());
        assert_eq!(quote["verification"]["level"], "INDICATIVE");
        assert_eq!(quote["verification"]["success"], false);
        let requested_ms = xone_observability::now_ms();
        let (status, cached) = call(&api, "POST", url, legacy, true).await;
        assert_eq!(status, StatusCode::OK, "{cached}");
        quote_cache::assert_cached_quote(&quote, cached, requested_ms);

        let mut verified = body.clone();
        verified["verification"] = json!("VERIFIED");
        assert_eq!(
            call(&api, "POST", "/v1/quotes", verified, true).await,
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"error": "INDEPENDENT_SIMULATION_UNAVAILABLE"})
            )
        );
        body["constraints"]["allowSources"] = json!(["rfq"]);
        assert_eq!(
            call(&api, "POST", "/v1/quotes", body, true).await,
            (StatusCode::NOT_FOUND, json!({"error": "NO_ROUTE"}))
        );
    }
}

#[tokio::test]
async fn unified_quotes_require_explicit_mode_verification_addresses_and_string_amounts() {
    let f = data();
    let api = api(&source(&f));
    let invalid = (StatusCode::BAD_REQUEST, json!({"error": "INVALID_REQUEST"}));
    for (_, legacy) in both_modes(&f) {
        let body = unified(legacy.clone());
        let send = |value| call(&api, "POST", "/v1/quotes", value, true);
        assert_eq!(send(legacy).await, invalid);
        let mut unsupported = body.clone();
        unsupported["verification"] = json!("fast");
        assert_eq!(
            send(unsupported).await,
            (
                StatusCode::BAD_REQUEST,
                json!({"error": "VERIFICATION_UNSUPPORTED"})
            )
        );
        for key in ["mode", "verification", "caller", "recipient"] {
            let mut missing = body.clone();
            missing.as_object_mut().unwrap().remove(key);
            let expected = if matches!(key, "caller" | "recipient") {
                "QUOTE_ADDRESSES_REQUIRED"
            } else {
                "INVALID_REQUEST"
            };
            assert_eq!(
                send(missing).await,
                (StatusCode::BAD_REQUEST, json!({"error": expected}))
            );
        }
        let mut estimate = body.clone();
        estimate["caller"] = json!("");
        estimate["recipient"] = json!("");
        assert_eq!(
            send(estimate).await,
            (
                StatusCode::BAD_REQUEST,
                json!({"error": "QUOTE_ADDRESSES_REQUIRED"})
            )
        );
        for (key, value) in [
            ("kind", body["mode"].clone()),
            ("mode", json!("exact_in")),
            ("caller", json!("invalid")),
            ("recipient", json!(xone_domain::singleton::ZERO_ADDRESS)),
            ("sellAmount", json!(12)),
            ("buyAmount", json!(12)),
            ("maxSellAmount", json!(12)),
            (
                if body["mode"] == "EXACT_IN" {
                    "buyAmount"
                } else {
                    "sellAmount"
                },
                json!("12"),
            ),
        ] {
            let mut bad = body.clone();
            bad[key] = value;
            assert_eq!(send(bad).await, invalid, "{key}");
        }
        let amount = if body["mode"] == "EXACT_IN" {
            "sellAmount"
        } else {
            "buyAmount"
        };
        for key in ["mode", "verification", "slippageBps", amount] {
            // Send duplicate keys on the wire, before any JSON map can collapse them.
            let raw = body
                .to_string()
                .replacen('{', &format!(r#"{{"{key}":{},"#, body[key]), 1);
            assert_eq!(
                call_raw(&api, "POST", "/v1/quotes", raw, true).await,
                invalid
            );
        }
    }
}

#[tokio::test]
async fn unified_quotes_authorize_before_parsing_and_share_the_legacy_quota() {
    let mut config = config_with_cost("0");
    config.config.api.requests_per_minute = 1;
    let api = Api::new(config).unwrap();
    let post = |url, auth| call(&api, "POST", url, Value::Null, auth);
    assert_eq!(post("/v1/quotes", false).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(post("/v1/quotes", true).await.0, StatusCode::BAD_REQUEST);
    for url in ["/v1/quote", "/v1/quote-exact-out", "/v1/quotes"] {
        assert_eq!(post(url, true).await.0, StatusCode::TOO_MANY_REQUESTS);
    }
}

#[tokio::test]
async fn missing_swap_evidence_is_specific_to_the_direct_funded_pair() {
    let f = data();
    let mut bank = source(&f);
    bank.reference.block.chain_key = "evm:1".into();
    bank.pools.truncate(1);
    let p = &mut bank.pools[0];
    p.chain_key = "evm:1".into();
    p.protocol = "uniswap-v2".into();
    p.adapter_version = "uniswap-v2/1".into();
    let v2 = p.v2.as_mut().unwrap();
    v2.swap = None;
    v2.factory = "0x5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f".into();
    bank.reference.adapter_set_hash = hash(&[p.adapter_version.clone()]).unwrap();
    let mut req = request(&f);
    req["chainKey"] = json!(p.chain_key);
    req["buyToken"] = json!(p.token1);
    req["buyAmount"] = json!("1000");
    req["maxSellAmount"] = json!("10000");
    let setup = |mut s: Snapshot| {
        let mut c = config_with_cost("0");
        c.config.chains[0].key = s.reference.block.chain_key.clone();
        let api = Api::new(c).unwrap();
        s.reference.scope_hash = scope_hash(&s.pools).unwrap();
        api.replica.install_baseline(s).unwrap();
        api
    };
    let api = setup(bank.clone());
    let url = "/v1/quote-exact-out";
    for (path, body) in [(url, req.clone()), ("/v1/quotes", unified(req.clone()))] {
        assert_eq!(
            call(&api, "POST", path, body, true).await,
            (
                StatusCode::NOT_FOUND,
                json!({"error":"NO_ROUTE","reason":"MISSING_V2_SWAP_STATE"})
            )
        );
    }
    assert_eq!(
        api.quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap_err()
            .0,
        "NO_ROUTE"
    );
    let (status, options) = call(&api, "GET", "/v1/quote-options", Value::Null, true).await;
    assert_eq!(status, StatusCode::OK);
    let chain = options["chains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["chainKey"] == "evm:1")
        .unwrap();
    assert_eq!(
        chain["pools"][0]["estimateOnlyExactOutReason"],
        "MISSING_V2_SWAP_STATE"
    );
    let mut estimate = req.clone();
    for key in ["caller", "recipient"] {
        estimate.as_object_mut().unwrap().remove(key);
    }
    let (status, quote) = call(&api, "POST", url, estimate, true).await;
    assert_eq!(status, StatusCode::OK, "{quote}");
    assert_eq!(quote["estimateOnly"], true);
    assert!(quote.get("quoteId").is_none());

    let generic = (StatusCode::NOT_FOUND, json!({"error":"NO_ROUTE"}));
    // A reserve-only V2 pool is not probed in funded mode. A parallel
    // V3 pool with an incomplete bitmap must not hide that separate gap.
    let mut mixed = bank.clone();
    let (mut limited, _) = tick_word_pair();
    let pair = &mixed.pools[0];
    limited.chain_key.clone_from(&pair.chain_key);
    limited.token0.clone_from(&pair.token0);
    limited.token1.clone_from(&pair.token1);
    let state = limited.v3.as_mut().unwrap();
    state.factory = "0x1f98431c8ad98523631ae4a59f267346ea31f984".into();
    state.factory_code_sha256 =
        "fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572".into();
    mixed.reference.adapter_set_hash = hash(&[&pair.adapter_version, &limited.adapter_version]).unwrap();
    mixed.pools.push(limited);
    let mixed_api = setup(mixed);
    for (path, body) in [(url, req.clone()), ("/v1/quotes", unified(req.clone()))] {
        assert_eq!(call(&mixed_api, "POST", path, body, true).await, generic);
    }
    for (key, value) in [
        ("sellToken", json!(format!("0x{:040x}", 33))),
        ("recipient", req["buyToken"].clone()),
        ("buyAmount", json!(bank.pools[0].reserve1)),
        ("constraints", json!({"maxHops":1,"allowSources":["other"]})),
    ] {
        let mut other = req.clone();
        other[key] = value;
        assert_eq!(call(&api, "POST", url, other, true).await, generic, "{key}");
    }
    // Another incoming asset or a distinct reason on a parallel pair makes
    // it unsafe to attribute the request to a single gap.
    for direct in [false, true] {
        let mut mixed = bank.clone();
        let mut extra = mixed.pools[0].clone();
        extra.pool_id = format!("0x{:040x}", 45);
        if direct {
            extra.v2.as_mut().unwrap().factory = format!("0x{:040x}", 46);
        } else {
            extra.token0 = format!("0x{:040x}", 47);
        }
        mixed.pools.push(extra);
        assert_eq!(
            call(&setup(mixed), "POST", url, req.clone(), true).await,
            generic
        );
    }
}

#[tokio::test]
async fn common_v2_prefix_replays_once_and_funds_both_branches() {
    assert_shared_v2_flow(false, false, false).await;
}

#[tokio::test]
async fn common_v2_prefix_finds_the_best_atomic_split_of_two_branches() {
    assert_shared_v2_flow(false, true, false).await;
}

#[tokio::test]
async fn shared_v2_dag_funds_branches_and_rejoins_before_the_last_swap() {
    assert_shared_v2_flow(true, false, false).await;
}

#[tokio::test]
async fn shared_v2_dag_finds_the_best_atomic_split_of_two_branches() {
    assert_shared_v2_flow(true, true, false).await;
}

#[tokio::test]
async fn single_route_winner_keeps_a_distinct_shared_prefix_candidate() {
    assert_shared_v2_flow(false, false, true).await;
}

fn shared_v2_snapshot(dag: bool, atomic_split: bool, direct_wins: bool, scale: u128) -> Snapshot {
    let f = data();
    let mut snapshot = source(&f);
    let address = |i: u8| format!("0x{i:040x}");
    let template = snapshot.pools[0].clone();
    let mut definitions = vec![
        (10, 1, 2, "10000000"),
        (11, 2, 4, if atomic_split { "50" } else { "80000" }),
        (12, 2, 3, if atomic_split { "100" } else { "150000" }),
        (13, 3, 4, if atomic_split { "100" } else { "150000" }),
    ];
    if dag {
        definitions.push((14, 4, 5, "10000000"));
    }
    if direct_wins {
        definitions.push((15, 1, 4, "10000000000"));
    }
    snapshot.pools = definitions
        .into_iter()
        .map(|(id, from, to, reserve)| {
            let mut pool = template.clone();
            pool.pool_id = address(id);
            pool.token0 = address(from);
            pool.token1 = address(to);
            pool.reserve0 = (reserve.parse::<u128>().unwrap() * scale).to_string().parse().unwrap();
            pool.reserve1 = pool.reserve0.clone();
            let data = &mut *pool;
            let swap = data.v2.as_mut().unwrap().swap.as_mut().unwrap();
            swap.raw_balance0 = data.reserve0.clone();
            swap.raw_balance1 = data.reserve1.clone();
            pool
        })
        .collect();
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    snapshot.reference.adapter_set_hash = hash(&[&template.adapter_version]).unwrap();
    snapshot
}

#[tokio::test]
async fn shared_dag_work_limits_survive_unified_quote_and_cache_in_both_modes() {
    // Scaling all the reserves and amounts preserves the two useful routes
    // but makes the integer refinement interval exceed 32 replay attempts.
    let scale = 1_000_000_000_000u128;
    let snapshot = shared_v2_snapshot(true, false, false, scale);
    let mut config = config_with_cost("0");
    config.config.routing.max_hops = 4;
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let address = |i: u8| format!("0x{i:040x}");
    for (url, kind, key, total) in [
        ("/v1/quote", "EXACT_IN", "sellAmount", 130_005u128),
        ("/v1/quote-exact-out", "EXACT_OUT", "buyAmount", 60_001),
    ] {
        let mut body = json!({
            "chainKey":"evm:31337", "kind":kind, "sellToken":address(1), "buyToken":address(5),
            "caller":address(20), "recipient":address(21), "slippageBps":50, "verification":"FAST"
        });
        body[key] = json!((total * scale).to_string());
        if kind == "EXACT_OUT" {
            body["maxSellAmount"] = json!((300_000 * scale).to_string());
        }
        let (status, quote) = call(&api, "POST", url, body.clone(), true).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        let quality = &quote["quality"];
        let dag = &quality["sharedSearch"]["sharedDag"];
        assert!(quality["sharedDag"]["candidateHash"].is_string());
        assert!(dag["attempts"].as_u64().unwrap() > 0);
        assert_eq!(dag["integerReplays"], 0);
        assert_eq!(dag["integerTruncated"], false);
        assert!(dag["refinementReplays"].as_u64().unwrap() >= 32);
        assert_eq!(dag["refinementTruncated"], true, "{dag}");
        assert_eq!(quality["budgetExhausted"], true);
        assert_eq!(quality["sharedRefinementDeadlineHit"], false);
        assert!(quality["budgetReasons"].as_array().unwrap()
            .contains(&json!("SHARED_DAG_REFINEMENT_LIMIT")));
        let (status, cached) = call(&api, "POST", "/v1/quotes", unified(body), true).await;
        assert_eq!(status, StatusCode::OK, "{cached}");
        assert_eq!(cached["quoteId"], quote["quoteId"]);
        assert_eq!(cached["quality"]["sharedSearch"], quality["sharedSearch"]);
        assert_eq!(cached["quality"]["budgetReasons"], quality["budgetReasons"]);
    }
}

async fn assert_shared_v2_flow(dag: bool, atomic_split: bool, direct_wins: bool) {
    let snapshot = shared_v2_snapshot(dag, atomic_split, direct_wins, 1);
    let address = |i: u8| format!("0x{i:040x}");
    let mut config = config_with_cost("0");
    if dag {
        config.config.routing.max_hops = 4;
    }
    if direct_wins {
        // Retain the two-branch prefix as a distinct topology, without mixing
        // a third direct route into its ordered basis.
        config.config.routing.max_splits = 2;
    }
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    let request = json!({
        "chainKey":"evm:31337", "sellToken":address(1), "buyToken":address(if dag { 5 } else { 4 }),
        "caller":address(20), "recipient":address(21), "slippageBps":50,
        "verification":"FAST"
    });
    let amount = |value: &Value| value.as_str().unwrap().parse::<u128>().unwrap();
    for (url, kind, key, total) in [
        (
            "/v1/quote",
            "EXACT_IN",
            "sellAmount",
            if atomic_split { "41" } else { "130005" },
        ),
        (
            "/v1/quote-exact-out",
            "EXACT_OUT",
            "buyAmount",
            if atomic_split { "41" } else { "60001" },
        ),
    ] {
        let mut body = request.clone();
        body["kind"] = json!(kind);
        body[key] = json!(total);
        if kind == "EXACT_OUT" {
            body["maxSellAmount"] = json!("300000");
        }
        let (status, quote) = call(&api, "POST", url, body, true).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        let field = if dag { "sharedDag" } else { "sharedPrefix" };
        let flow = &quote["quality"][field];
        let stats = &quote["quality"]["sharedSearch"][field];
        assert!(stats["attempts"].as_u64().unwrap() > 0);
        assert!(stats["branchEvaluations"].as_u64().unwrap() > 0);
        assert_eq!(
            flow["executionSupported"], false,
            "routes: {}",
            quote["routes"]
        );
        let basis = &flow["basisPlanHash"];
        assert!(basis.is_string());
        if direct_wins {
            assert_eq!(quote["routes"].as_array().unwrap().len(), 1);
            let edges = if kind == "EXACT_IN" {
                &quote["routes"][0]["path"]["edges"]
            } else {
                &quote["routes"][0]["edges"]
            };
            assert_eq!(edges[0]["pool_id"], address(15));
            assert_ne!(basis, &quote["planHash"]);
        }
        let candidate = &flow["candidate"];
        let steps = candidate["steps"].as_array().unwrap();
        assert_eq!(steps[0]["edges"][0]["pool_id"], address(10));
        assert_eq!(steps[0]["amountIn"], candidate["sellAmount"]);
        assert_eq!(steps[1]["inputFromSteps"], json!([0]));
        assert_eq!(steps[2]["inputFromSteps"], json!([0]));
        assert_eq!(
            amount(&steps[0]["amountOut"]),
            amount(&steps[1]["amountIn"]) + amount(&steps[2]["amountIn"])
        );
        if dag {
            assert_eq!(steps.len(), 5);
            let tail = &steps[4];
            assert_eq!(tail["edges"][0]["pool_id"], address(14));
            let dependencies = tail["inputFromSteps"].as_array().unwrap();
            assert_eq!(dependencies.len(), 2);
            assert_eq!(
                amount(&tail["amountIn"]),
                dependencies
                    .iter()
                    .map(|index| amount(&steps[index.as_u64().unwrap() as usize]["amountOut"]))
                    .sum()
            );
            assert_eq!(tail["amountOut"], candidate["buyAmount"]);
            assert_eq!(
                flow["candidateHash"],
                hash(&("xone-shared-v2-dag/7", basis, candidate)).unwrap()
            );
        } else {
            assert_eq!(steps.len(), 3);
            assert_eq!(
                amount(&candidate["buyAmount"]),
                amount(&steps[1]["amountOut"]) + amount(&steps[2]["amountOut"])
            );
            assert_eq!(
                flow["candidateHash"],
                hash(&("xone-shared-v2-prefix/3", basis, candidate)).unwrap()
            );
        }
        for step in steps {
            let edges = step["edges"].as_array().unwrap();
            let reserve_for = |edge: &Value| {
                let pool = snapshot
                    .pools
                    .iter()
                    .find(|pool| edge["pool_id"] == pool.pool_id)
                    .unwrap();
                pool.reserve0.to_string().parse::<u128>().unwrap()
            };
            if kind == "EXACT_IN" {
                let output = edges.iter().fold(amount(&step["amountIn"]), |input, edge| {
                    let reserve = reserve_for(edge);
                    input * 997 * reserve / (reserve * 1000 + input * 997)
                });
                assert_eq!(output, amount(&step["amountOut"]));
            } else {
                let input = edges
                    .iter()
                    .rev()
                    .fold(amount(&step["amountOut"]), |output, edge| {
                        let reserve = reserve_for(edge);
                        reserve * output * 1000 / ((reserve - output) * 997) + 1
                    });
                assert_eq!(input, amount(&step["amountIn"]));
            }
        }
        if kind == "EXACT_OUT" {
            assert_eq!(candidate["buyAmount"], total);
        } else {
            assert_eq!(candidate["sellAmount"], total);
        }
        if dag || atomic_split {
            // Independent integer oracle using the test bank's reserves.
            let forward =
                |reserve: u128, input: u128| input * 997 * reserve / (reserve * 1000 + input * 997);
            let reverse = |reserve: u128, output: u128| {
                let remaining = reserve.checked_sub(output).filter(|n| *n > 0)?;
                Some(reserve * output * 1000 / (remaining * 997) + 1)
            };
            let (direct, other) = if atomic_split {
                (50, 100)
            } else {
                (80_000, 150_000)
            };
            let sell = total.parse::<u128>().unwrap();
            let grid = |available| {
                let parts = if atomic_split { available } else { 32 };
                (1..parts).map(move |i| {
                    let first = available * i / parts;
                    if steps[1]["edges"][0]["pool_id"] == address(11) {
                        first
                    } else {
                        available - first
                    }
                })
            };
            if kind == "EXACT_IN" {
                let available = forward(10_000_000, sell);
                let replay = |left| {
                    let a = forward(direct, left);
                    let b = forward(other, forward(other, available - left));
                    (a > 0 && b > 0).then(|| {
                        if dag {
                            forward(10_000_000, a + b)
                        } else {
                            a + b
                        }
                    })
                };
                let output = grid(available).filter_map(replay).max().unwrap();
                let selected = amount(&candidate["buyAmount"]);
                if atomic_split {
                    assert_eq!(output, if dag { 27 } else { 28 });
                    assert_eq!(selected, output);
                } else {
                    assert_eq!(output, 69_191);
                    let best = (1..available).filter_map(replay).max().unwrap();
                    assert!(
                        selected > output && selected <= best,
                        "{selected} in ({output}, {best}]"
                    );
                }
            } else {
                let required = if dag {
                    reverse(10_000_000, sell).unwrap()
                } else {
                    sell
                };
                let replay = |left| {
                    let a = reverse(direct, left)?;
                    let b = reverse(other, reverse(other, required - left)?)?;
                    reverse(10_000_000, a + b)
                };
                let input = grid(required).filter_map(replay).min().unwrap();
                let selected = amount(&candidate["sellAmount"]);
                if atomic_split {
                    assert_eq!(input, if dag { 75 } else { 73 });
                    assert_eq!(selected, input);
                } else {
                    assert_eq!(input, 101_244);
                    let best = (1..required).filter_map(replay).min().unwrap();
                    assert!(
                        selected < input && selected >= best,
                        "{selected} in [{best}, {input})"
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn head_policy_checks_both_quote_modes_estimates_and_cache_hits() {
    use std::sync::{Arc, Mutex};

    let f = data();
    let snapshot = source(&f);
    let bank = snapshot.reference.clone();
    let observation = Arc::new(Mutex::new(json!({
        "snapshotRef": bank,
        "observedHead": bank.block,
    })));
    let body = observation.clone();
    let source_auth = "state-policy-owner-test-credential";
    let owner = axum::Router::new().route(
        "/internal/chains/evm:31337/quote-head",
        axum::routing::get(move |headers: axum::http::HeaderMap| {
            let body = body.clone();
            async move {
                assert_eq!(headers["authorization"], format!("Bearer {source_auth}"));
                let mut value = body.lock().unwrap().clone();
                if value.get("observedAtMs").is_none() {
                    value["observedAtMs"] = json!(std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64);
                }
                axum::Json(value)
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    let mut config = config_with_cost("0");
    // Stale observations wait until the deadline. Use a deterministic
    // single-route comparison to isolate head policy from split refinement.
    config.config.routing.max_splits = 1;
    config.config.api.quote_timeout_ms = 1500;
    config.config.journal.source_urls = vec![source_url.clone()];
    config
        .config
        .journal
        .source_auth_tokens
        .insert(source_url, source_auth.into());
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();

    let same = observation.lock().unwrap().clone();
    let mut ahead = same.clone();
    ahead["observedHead"]["number_or_slot"] = json!(bank.block.number_or_slot + 1);
    ahead["observedHead"]["hash"] = json!(format!("0x{}", "ab".repeat(32)));
    ahead["observedHead"]["parent_hash"] = json!(bank.block.hash);

    for (url, body) in both_modes(&f) {
        for estimate in [false, true] {
            let mut request = body.clone();
            if estimate {
                let fields = request.as_object_mut().unwrap();
                fields.remove("caller");
                fields.remove("recipient");
            }
            *observation.lock().unwrap() = same.clone();
            let (status, legacy) = call(&api, "POST", url, request.clone(), true).await;
            assert_eq!(status, StatusCode::OK, "{legacy}");
            assert!(legacy.get("statePolicy").is_none());

            request["statePolicy"] = json!({"consistency": "HEAD", "maxAgeBlocks": 0});
            let (status, exact) = call(&api, "POST", url, request.clone(), true).await;
            assert_eq!(status, StatusCode::OK, "{exact}");
            assert_eq!(exact["grossBuyAmount"], legacy["grossBuyAmount"]);
            assert_eq!(exact["statePolicy"], request["statePolicy"]);
            assert_eq!(exact["stateAgeBlocks"], 0);
            assert_eq!(exact["observedHead"], same["observedHead"]);
            assert_eq!(exact["finality"], "UNKNOWN");
            assert!(exact["stateAgeMs"].is_u64());
            if estimate {
                assert!(exact.get("validity").is_none());
            } else {
                assert_eq!(exact["validity"]["maxBlock"], bank.block.number_or_slot);
            }

            *observation.lock().unwrap() = ahead.clone();
            let (status, old) = call(&api, "POST", url, request.clone(), true).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{old}");
            assert_eq!(old["error"], "STATE_TOO_OLD");
            if !estimate {
                let (status, stale) =
                    call(&api, "POST", "/v1/quotes", unified(request.clone()), true).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{stale}");
                assert_eq!(stale["error"], "STATE_TOO_OLD");
            }

            request["statePolicy"]["maxAgeBlocks"] = json!(1);
            let (status, boundary) = call(&api, "POST", url, request.clone(), true).await;
            assert_eq!(status, StatusCode::OK, "{boundary}");
            assert_eq!(boundary["stateAgeBlocks"], 1);
            assert_eq!(boundary["observedHead"], ahead["observedHead"]);
            if !estimate {
                assert_ne!(exact["requestHash"], boundary["requestHash"]);
                assert_eq!(boundary["validity"]["maxBlock"], bank.block.number_or_slot + 1);
            }

            for invalid in [
                ("canonical_epoch", json!(bank.canonical_epoch + 1)),
                ("online_generation", json!(bank.online_generation + 1)),
                ("writer_epoch", json!(bank.writer_epoch + 1)),
            ] {
                let mut wrong = ahead.clone();
                wrong["snapshotRef"][invalid.0] = invalid.1;
                *observation.lock().unwrap() = wrong;
                let (status, rejected) = call(&api, "POST", url, request.clone(), true).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{rejected}");
                assert_eq!(rejected["error"], "QUOTE_HEAD_UNAVAILABLE");
            }
            let mut stale = ahead.clone();
            stale["observedAtMs"] = json!(1);
            *observation.lock().unwrap() = stale;
            let (status, rejected) = call(&api, "POST", url, request, true).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{rejected}");
            assert_eq!(rejected["error"], "QUOTE_HEAD_UNAVAILABLE");
        }
    }
    server.abort();
}

#[tokio::test]
async fn source_allowlist_applies_to_both_quote_modes_and_addressless_estimates() {
    let f = data();
    let api = api(&source(&f));
    for (url, body) in both_modes(&f) {
        for estimate_only in [false, true] {
            let mut body = body.clone();
            if estimate_only {
                let fields = body.as_object_mut().unwrap();
                fields.remove("caller");
                fields.remove("recipient");
            }
            body["constraints"] = json!({"maxHops": 3});
            let (status, legacy) = call(&api, "POST", url, body.clone(), true).await;
            assert_eq!(status, StatusCode::OK, "{legacy}");

            body["constraints"]["allowSources"] = json!(["local-amm", "rfq"]);
            let (status, allowed) = call(&api, "POST", url, body.clone(), true).await;
            assert_eq!(status, StatusCode::OK, "{allowed}");
            assert_eq!(allowed["grossBuyAmount"], legacy["grossBuyAmount"]);
            if estimate_only {
                let candidate_pools = legacy["quality"]["candidatePoolIds"].as_array().unwrap();
                assert!(!candidate_pools.is_empty(), "{legacy}");
                assert_eq!(
                    allowed["quality"]["candidatePoolIds"].as_array(),
                    Some(candidate_pools)
                );
            } else {
                assert_ne!(allowed["requestHash"], legacy["requestHash"]);
            }

            for sources in [json!([]), json!(["rfq"])] {
                body["constraints"]["allowSources"] = sources;
                let (status, denied) = call(&api, "POST", url, body.clone(), true).await;
                assert_eq!(status, StatusCode::NOT_FOUND, "{denied}");
                assert_eq!(denied["error"], "NO_ROUTE");
            }
        }
    }
}

#[tokio::test]
async fn addressless_estimates_disclose_history_gaps_and_pool_exclusions_from_their_snapshot() {
    let f = data();
    let mut snapshot = source(&f);
    let height = snapshot.reference.block.number_or_slot;
    snapshot.history_gaps = vec![Gap {
        from: height - 3,
        to: height - 1,
        reason: "HEAD_FIRST_HISTORY_DECOUPLED".into(),
    }];
    let mut excluded =
        serde_json::from_str::<Snapshot>(include_str!("../../../test/fixtures/evm/baseline.json"))
            .unwrap()
            .pools
            .remove(0);
    excluded.pool_id = "0x000000000000000000000000000000000000abcd".into();
    excluded.token0 = snapshot.pools[0].token0.clone();
    excluded.token1 = snapshot.pools[0].token1.clone();
    excluded.token_behavior = "unknown".into();
    let excluded_id = excluded.pool_id.clone();
    let mut adapters = [
        snapshot.pools[0].adapter_version.clone(),
        excluded.adapter_version.clone(),
    ];
    adapters.sort();
    snapshot.reference.adapter_set_hash = hash(&adapters).unwrap();
    snapshot.pools.push(excluded);
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let api = api(&snapshot);
    let mut exact_out = request(&f);
    let fields = exact_out.as_object_mut().unwrap();
    fields.remove("caller");
    fields.remove("recipient");
    let exact_in = json!({
        "chainKey": exact_out["chainKey"], "kind": "EXACT_IN",
        "sellToken": exact_out["sellToken"], "buyToken": exact_out["buyToken"],
        "sellAmount": f["grid"]["best_required_input"], "slippageBps": 50, "verification": "FAST",
    });
    let estimates = [("/v1/quote", exact_in), ("/v1/quote-exact-out", exact_out)];

    for (url, body) in &estimates {
        let (status, quote) = call(&api, "POST", url, body.clone(), true).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(quote["estimateOnly"], true);
        assert_unpriced(&quote, "AMOUNT_ESTIMATE_ONLY");
        assert_eq!(quote["snapshotRef"], json!(snapshot.reference));
        let quality = &quote["quality"];
        assert_eq!(quality["historyIndependent"], true);
        assert_eq!(quality["historyGaps"], json!(snapshot.history_gaps));
        assert_eq!(
            quality["excludedPools"][&excluded_id],
            "TOKEN_BEHAVIOR_UNSUPPORTED"
        );
        assert!(!quality["candidatePoolIds"]
            .as_array()
            .unwrap()
            .contains(&json!(excluded_id)));
    }

    snapshot.reference.journal_seq += 1;
    snapshot.reference.online_generation += 1;
    snapshot.history_gaps.clear();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    for (url, body) in estimates {
        let (status, quote) = call(&api, "POST", url, body, true).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(quote["snapshotRef"], json!(snapshot.reference));
        assert_eq!(quote["quality"]["historyIndependent"], true);
        assert_eq!(quote["quality"]["historyGaps"], json!([]));
    }
}

// The original program enumerated a fixed grid. Integer refinement may beat
// its minimum. Replay every hop, including shared reserves in execution order.
fn assert_grid_or_better(f: &Value, quote: &Value) {
    let grid = &f["grid"];
    let required = quote["requiredSellAmount"]
        .as_str()
        .unwrap()
        .parse::<BigUint>()
        .unwrap();
    let original = grid["best_required_input"]
        .as_str()
        .unwrap()
        .parse::<BigUint>()
        .unwrap();
    let mut pools = source(f).pools;
    let mut sold = BigUint::default();
    let mut bought = BigUint::default();
    let routes: Vec<xone_routing::exact_out::ExactOutPathQuote> =
        serde_json::from_value(quote["routes"].clone()).unwrap();
    for route in routes {
        assert_eq!(route.amounts.len(), route.edges.len() + 1);
        assert_eq!(route.amounts.first(), Some(&route.amount_in));
        assert_eq!(route.amounts.last(), Some(&route.amount_out));
        for (edge, amounts) in route.edges.iter().zip(route.amounts.windows(2)) {
            let pool = pools
                .iter_mut()
                .find(|p| p.pool_id == edge.pool_id)
                .unwrap();
            let pool = &mut **pool;
            let (x, y) = if edge.zero_for_one {
                (&mut pool.reserve0.0, &mut pool.reserve1.0)
            } else {
                (&mut pool.reserve1.0, &mut pool.reserve0.0)
            };
            let output = &amounts[1].0;
            assert!(output < y);
            let input = &*x * output * 1000u32 / ((&*y - output) * 997u32) + 1u32;
            assert_eq!(amounts[0].0, input);
            *x += input;
            *y -= output;
        }
        sold += route.amount_in.0;
        bought += route.amount_out.0;
    }
    assert_eq!(sold, required);
    assert_eq!(bought.to_string(), grid["target_output"].as_str().unwrap());
    assert!(required <= original);
    let allocation = &quote["quality"]["allocationSearch"];
    let extra = allocation["offGridEvaluations"]
        .as_u64()
        .unwrap_or_default();
    assert_eq!(
        allocation["evaluations"].as_u64().unwrap(),
        grid["plans"].as_array().unwrap().len() as u64 + extra
    );
    if required < original {
        assert_eq!(allocation["selectedOutsideGrid"], true);
    }
}

#[tokio::test]
async fn exact_out_http_matches_original_grid_and_has_distinct_amount_and_plan_contracts() {
    let f = data();
    let s = source(&f);
    let api = api(&s);
    let req = request(&f);
    let (code, q) = call(&api, "POST", "/v1/quote-exact-out", req.clone(), true).await;
    assert_eq!(code, StatusCode::OK, "{q}");
    assert_grid_or_better(&f, &q);
    assert_eq!(q["consumedIn"], q["requiredSellAmount"]);
    assert_eq!(q["grossBuyAmount"], req["buyAmount"]);
    assert_eq!(q["minBuyAmount"], req["buyAmount"]);
    assert_eq!(q["refund"], "0");
    assert_eq!(q["routes"].as_array().unwrap().len(), 3);
    assert_eq!(
        q["quality"]["allocationSearch"]["exhaustiveWithinGrid"],
        true
    );
    assert_eq!(q["costs"]["chainFeeCompleteness"], "UNAVAILABLE");
    assert_eq!(
        q["quality"]["costRanking"]["objective"],
        "MINIMUM_REQUIRED_SELL_AMOUNT"
    );
    assert!(q["netSellAmountEstimate"].is_null());
    assert_eq!(q["verification"]["level"], "INDICATIVE");
    assert_eq!(
        q["snapshotRef"],
        serde_json::to_value(&s.reference).unwrap()
    );
    let id = q["quoteId"].as_str().unwrap();
    assert!(id.starts_with("xo-"));
    let (code, e) = call(
        &api,
        "GET",
        &format!("/internal/quotes/{id}/evidence"),
        Value::Null,
        true,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(e["quote"], q);
    let plan: ExactOutPlan = serde_json::from_value(e["execution_plan"].clone()).unwrap();
    verify(&plan).unwrap();
    let required = &plan.allocation.required_input.0;
    assert_eq!(
        plan.max_sell_amount.0,
        (required * 10050u32 + 9999u32) / 10000u32
    );
    assert_eq!(
        plan.allocation.unused_input_budget.0,
        &plan.allocation.input_budget.0 - required
    );
    let requested_ms = xone_observability::now_ms();
    let (status, again) = call(&api, "POST", "/v1/quote-exact-out", req, true).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    quote_cache::assert_cached_quote(&q, again, requested_ms);
    for (path, expected) in [
        ("build", "EXECUTION_ADAPTER_UNSUPPORTED"),
        ("simulate", "INDEPENDENT_SIMULATION_UNAVAILABLE"),
    ] {
        let (code, v) = call(
            &api,
            "POST",
            &format!("/v1/quotes/{id}/{path}"),
            json!({}),
            true,
        )
        .await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(v["error"], expected);
    }
    // Bind amounts, deadlines, path metadata, engine, budget, and snapshot to the commitment.
    for field in ["plan_hash", "max_sell_amount", "min_buy_amount", "engine"] {
        let mut v = e["execution_plan"].clone();
        v[field] = if field.ends_with("amount") {
            json!("1")
        } else {
            json!("corrupt")
        };
        assert!(
            verify(&serde_json::from_value(v).unwrap()).is_err(),
            "{field}"
        );
    }
    let mut changed = plan.clone();
    changed.context.deadline_ms += 1;
    assert!(verify(&changed).is_err());
    let mut changed = plan.clone();
    changed.snapshot.canonical_epoch += 1;
    assert!(verify(&changed).is_err());
    let mut changed = plan.clone();
    changed.allocation.routes[0].amounts[0] = "1".parse().unwrap();
    assert!(verify(&changed).is_err());
    let mut overflow = plan.allocation.clone();
    overflow.input_budget.0 <<= 256usize;
    overflow.unused_input_budget.0 = &overflow.input_budget.0 - &overflow.required_input.0;
    assert!(xone_execution_plan::exact_out::build(
        &plan.context,
        &overflow,
        &plan.snapshot,
        &plan.economic_policy_hash
    )
    .is_err());
    let mut changed = plan;
    changed.allocation.unused_input_budget = "1".parse().unwrap();
    assert!(verify(&changed).is_err());
}
#[tokio::test]
async fn exact_out_http_rejects_invalid_targets_budgets_aliases_and_old_endpoint_conversion() {
    let f = data();
    let mut limited = config_with_cost("0");
    limited.config.routing.max_allocation_evaluations = Some(1);
    let limited = Api::new(limited).unwrap();
    limited.replica.install_baseline(source(&f)).unwrap();
    let mut tight = request(&f);
    tight["maxSellAmount"] = json!("1");
    let (code, rejected) = call(&limited, "POST", "/v1/quote-exact-out", tight, true).await;
    assert!(!code.is_success());
    assert_eq!(rejected["error"], "BUDGET_EXHAUSTED");
    // Exhaust the refinement set before concluding the input cap is too low.
    // A limited search reports BUDGET_EXHAUSTED instead of proving this.
    let mut config = config_with_cost("0");
    config.config.routing.max_allocation_evaluations = None;
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(source(&f)).unwrap();
    let req = request(&f);
    assert_eq!(
        call(&api, "POST", "/v1/quote-exact-out", req.clone(), false)
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&api, "POST", "/v1/quote", req.clone(), true).await.0,
        StatusCode::BAD_REQUEST
    );
    for (field, value, error) in [
        (
            "buyAmount",
            json!(123),
            "INVALID_REQUEST_AMOUNT_MUST_BE_STRING",
        ),
        ("buyAmount", json!("0"), "INVALID_REQUEST"),
        ("maxSellAmount", json!("1"), "EXACT_OUT_MAX_INPUT"),
        ("kind", json!("EXACT_IN"), "QUOTE_KIND_UNSUPPORTED"),
        (
            "caller",
            f["identities"]["factory"]["address"].clone(),
            "EXACT_OUT_UNMODELED_SELF_FUNDING",
        ),
        (
            "verification",
            json!("VERIFIED"),
            "INDEPENDENT_SIMULATION_UNAVAILABLE",
        ),
        ("constraints", json!({"maxHops":0}), "INVALID_HOP_LIMIT"),
    ] {
        let mut bad = req.clone();
        bad[field] = value;
        let (code, v) = call(&api, "POST", "/v1/quote-exact-out", bad, true).await;
        assert!(!code.is_success(), "{field}: {v}");
        assert_eq!(v["error"], error, "{field}");
    }
    let mut bad = req.clone();
    bad["sellAmount"] = json!("123");
    assert_eq!(
        call(&api, "POST", "/v1/quote-exact-out", bad, true).await.0,
        StatusCode::BAD_REQUEST
    );
    let (code, free) = call(&api, "POST", "/v1/quote-exact-out", req.clone(), true).await;
    assert_eq!(code, StatusCode::OK, "{free}");
    assert_grid_or_better(&f, &free);
    let mut capped = req;
    capped["maxSellAmount"] = free["requiredSellAmount"].clone();
    let (code, q) = call(&api, "POST", "/v1/quote-exact-out", capped, true).await;
    assert_eq!(code, StatusCode::OK, "{q}");
    assert_eq!(q["maxSellAmount"], q["requiredSellAmount"]);
    assert_eq!(q["unusedInputBudget"], "0");
}
#[tokio::test]
async fn exact_out_single_flight_reorg_invalidation_and_unsupported_scope_are_explicit() {
    let f = data();
    let mut s = source(&f);
    let api = api(&s);
    let req: xone_quote_api::ExactOutRequest = serde_json::from_value(request(&f)).unwrap();
    // Either request may win the flight. Check each age within its own
    // request window before comparing every other field.
    let quote = || async {
        let requested_ms = xone_observability::now_ms();
        let mut response = api.quote_exact_out(req.clone()).await.unwrap();
        quote_cache::assert_response_age(&response, requested_ms);
        response.as_object_mut().unwrap().remove("stateAgeMs");
        response
    };
    let (a, b) = tokio::join!(quote(), quote());
    assert_eq!(a, b);
    s.reference.online_generation += 1;
    s.reference.canonical_epoch += 1;
    s.reference.journal_seq += 1;
    api.replica.install_baseline(s).unwrap();
    let id = a["quoteId"].as_str().unwrap();
    for path in ["build", "simulate"] {
        assert_eq!(
            call(
                &api,
                "POST",
                &format!("/v1/quotes/{id}/{path}"),
                json!({}),
                true
            )
            .await
            .0,
            StatusCode::CONFLICT
        );
    }
    let b = api.quote_exact_out(req).await.unwrap();
    assert_ne!(a["quoteId"], b["quoteId"]);
    let mut legacy: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    legacy.pools[0].token0 = f["grid"]["paths"][0][0].as_str().unwrap().into();
    legacy.pools[0].token1 = f["grid"]["paths"][0][1].as_str().unwrap().into();
    legacy.reference.scope_hash = scope_hash(&legacy.pools).unwrap();
    let other = Api::new((*api.config).clone()).unwrap();
    other.replica.install_baseline(legacy).unwrap();
    assert_eq!(
        other
            .quote_exact_out(serde_json::from_value(request(&f)).unwrap())
            .await
            .unwrap_err()
            .0,
        "NO_ROUTE"
    );
}

#[tokio::test]
async fn exact_out_http_retains_a_feasible_whole_order_when_split_probe_fails() {
    // Structural, admitted-state regression only; no public history claim.
    let f = data();
    let mut s = source(&f);
    s.pools.truncate(1);
    let p = &mut s.pools[0];
    p.reserve0 = "997".parse().unwrap();
    p.reserve1 = "8".parse().unwrap();
    let v = p.v2.as_mut().unwrap().swap.as_mut().unwrap();
    v.raw_balance0 = "996".parse().unwrap();
    v.raw_balance1 = "8".parse().unwrap();
    let (sell, buy) = (p.token0.clone(), p.token1.clone());
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    let api = api(&s);
    let mut req = request(&f);
    req["sellToken"] = sell.into();
    req["buyToken"] = buy.into();
    req["buyAmount"] = "4".into();
    req["maxSellAmount"] = "1000".into();
    let (code, rejected) = call(&api, "POST", "/v1/quote-exact-out", req.clone(), true).await;
    assert!(!code.is_success());
    assert_eq!(rejected["error"], "EXACT_OUT_MAX_INPUT");
    for field in ["requiredSellAmount", "grossBuyAmount", "quoteId", "routes"] {
        assert!(rejected.get(field).is_none(), "{rejected}");
    }
    req["maxSellAmount"] = "1001".into();
    let (code, q) = call(&api, "POST", "/v1/quote-exact-out", req, true).await;
    assert_eq!(code, StatusCode::OK, "{q}");
    assert_eq!(q["requiredSellAmount"], "1001");
    assert_eq!(q["minBuyAmount"], "4");
    assert_eq!(q["maxSellAmount"], "1001");
    assert_eq!(q["routes"].as_array().unwrap().len(), 1);
    assert_eq!(q["quality"]["budgetExhausted"], false);
    assert_eq!(q["quality"]["budgetReasons"], json!([]));
}

#[tokio::test]
async fn unavailable_cost_exact_out_keeps_raw_input_objective_and_original_grid() {
    let f = data();
    let s = source(&f);
    for cost in ["0", "100"] {
        let api = api_with_cost(&s, cost);
        let (code, q) = call(&api, "POST", "/v1/quote-exact-out", request(&f), true).await;
        assert_eq!(code, StatusCode::OK, "{q}");
        assert_grid_or_better(&f, &q);
        assert_eq!(q["consumedIn"], q["requiredSellAmount"]);
        assert_eq!(q["grossBuyAmount"], f["grid"]["target_output"]);
        assert_eq!(q["costs"]["proposalActivationCostBuyToken"], "0");
        assert_eq!(q["costs"]["ignoredConfiguredActivationCostBuyToken"], cost);
        assert_eq!(q["costs"]["configuredActivationCostApplied"], false);
        assert_eq!(q["costs"]["chainFeeCompleteness"], "UNAVAILABLE");
        assert_eq!(
            q["quality"]["costRanking"]["objective"],
            "MINIMUM_REQUIRED_SELL_AMOUNT"
        );
        assert_eq!(q["quality"]["costRanking"]["costAdjustmentApplied"], false);
        assert_eq!(
            q["quality"]["allocationSearch"]["exhaustiveWithinGrid"],
            true
        );
        assert!(q["netSellAmountEstimate"].is_null());
        assert_eq!(q["verification"]["level"], "INDICATIVE");
    }
}
