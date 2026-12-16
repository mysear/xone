use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::Snapshot;
use xone_quote_api::{Api, QuoteRequest};
#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;
fn config() -> xone_config::ConfigSnapshot {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "explicit-api-test-credential-123456".into();
    cfg
}
fn baseline() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
}
fn request() -> Value {
    json!({"chainKey":"evm:31337","kind":"EXACT_IN","sellToken":"A","buyToken":"C","sellAmount":"10003","caller":"0x0000000000000000000000000000000000000001","recipient":"0x0000000000000000000000000000000000000002","slippageBps":50,"verification":"FAST"})
}

#[tokio::test]
async fn head_policy_requotes_on_the_new_bank_within_the_request_budget() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config();
    config.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    let api = Api::new(config).unwrap();
    let initial = baseline();
    api.replica.install_baseline(initial.clone()).unwrap();
    let mut next = initial.clone();
    next.reference.journal_seq += 1;
    next.reference.block.number_or_slot += 1;
    next.reference.block.parent_hash = initial.reference.block.hash.clone();
    next.reference.block.hash = format!("0x{}", "cd".repeat(32));
    next.pools[0].reserve1 = serde_json::from_value(json!("2000000")).unwrap();
    let commit = xone_domain::Record {
        reference: next.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        record_id: xone_domain::hash(&next.reference).unwrap(),
        payload_hash: xone_domain::hash(&next.pools).unwrap(),
        pools: next.pools.clone(),
        normalized_facts: None,
    };
    let reads = Arc::new(AtomicUsize::new(0));
    let owner = axum::Router::new().route(
        "/internal/chains/evm:31337/quote-head",
        axum::routing::get({
            let reads = reads.clone();
            let replica = api.replica.clone();
            let head = next.reference.block.clone();
            move || {
                let number = reads.fetch_add(1, Ordering::SeqCst);
                let reference = if number == 0 {
                    replica.apply(commit.clone()).unwrap();
                    initial.reference.clone()
                } else {
                    commit.reference.clone()
                };
                let head = head.clone();
                async move {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64;
                    axum::Json(
                        json!({"snapshotRef":reference,"observedHead":head,"observedAtMs":now}),
                    )
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    let mut request = request();
    let previous = api
        .quote(serde_json::from_value(request.clone()).unwrap())
        .await
        .unwrap();
    request["statePolicy"] = json!({"consistency":"HEAD","maxAgeBlocks":0});
    let quote = api
        .quote(serde_json::from_value(request).unwrap())
        .await
        .unwrap();
    let current = api.replica.view("evm:31337").unwrap();
    assert_eq!(quote["quoteViewId"], current.view_id);
    assert_eq!(quote["stateAgeBlocks"], 0);
    assert_ne!(quote["grossBuyAmount"], previous["grossBuyAmount"]);
    assert_eq!(reads.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn api_scope_string_amount_and_verification_semantics() {
    let api = Api::new(config()).unwrap();
    let handler = api.handler();
    let body = request();
    let response = handler
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/quote")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    api.replica.install_baseline(baseline()).unwrap();
    let token = api.config.token.clone();
    let call = |v: Value| {
        Request::builder()
            .method("POST")
            .uri("/v1/quote")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(v.to_string()))
            .unwrap()
    };
    let mut bad = body.clone();
    bad["sellAmount"] = json!(10003);
    assert_eq!(
        handler.clone().oneshot(call(bad)).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    let response = handler.clone().oneshot(call(body.clone())).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let v: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(v["consumedIn"], "10003");
    assert_eq!(v["verification"]["level"], "INDICATIVE");
    assert_eq!(v["refund"], "0");
    assert_eq!(v["quality"]["historyIndependent"], true);
    let mut verified = body;
    verified["verification"] = json!("VERIFIED");
    assert_eq!(
        handler.oneshot(call(verified)).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
}
#[tokio::test]
async fn duplicate_request_is_single_flight_and_reorg_rejects_old_build() {
    let api = Api::new(config()).unwrap();
    let mut snapshot = baseline();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    let r: QuoteRequest = serde_json::from_value(request()).unwrap();
    let (a, b) = tokio::join!(api.quote(r.clone()), api.quote(r));
    let a = a.unwrap();
    assert_eq!(a["quoteId"], b.unwrap()["quoteId"]);
    snapshot.reference.online_generation += 1;
    snapshot.reference.canonical_epoch += 1;
    snapshot.reference.journal_seq += 1;
    api.replica.install_baseline(snapshot).unwrap();
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/v1/quotes/{}/build",
                    a["quoteId"].as_str().unwrap()
                ))
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
}
#[tokio::test]
async fn per_tenant_quota_is_enforced() {
    let mut c = config();
    c.config.api.requests_per_minute = 1;
    let api = Api::new(c).unwrap();
    api.replica.install_baseline(baseline()).unwrap();
    let call = |token: &str| {
        api.handler().oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/quote")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(request().to_string()))
                .unwrap(),
        )
    };
    let denied = call("invalid").await.unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    assert!(!denied.headers().contains_key("retry-after"));
    let start = xone_observability::now_ms();
    let ok = call(&api.config.token).await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);
    assert!(!ok.headers().contains_key("retry-after"));
    let mut limited = call(&api.config.token).await.unwrap();
    if limited.status() == StatusCode::OK {
        // A request spanning the reset boundary can consume the next minute's quota.
        assert_ne!(start / 60_000, xone_observability::now_ms() / 60_000);
        limited = call(&api.config.token).await.unwrap();
    }
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry = limited.headers()["retry-after"].to_str().unwrap();
    assert!((1..=60).contains(&retry.parse::<u64>().unwrap()));
}

#[tokio::test]
async fn actual_quote_uses_three_physical_routes_and_reports_grid_search() {
    let mut cfg = config();
    cfg.config.routing.max_splits = 3;
    cfg.config.routing.split_parts = 6;
    cfg.config.routing.max_expansions = 1_000;
    cfg.config.api.quote_timeout_ms = 5_000;
    let api = Api::new(cfg).unwrap();
    let mut snapshot = baseline();
    let mut direct = snapshot.pools.last().unwrap().clone();
    direct.reserve0 = "1000".parse().unwrap();
    direct.reserve1 = "1000".parse().unwrap();
    snapshot.pools = (0..3)
        .map(|i| {
            let mut p = direct.clone();
            p.pool_id = format!("ac-{i}");
            p
        })
        .collect();
    snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let mut req = request();
    req["sellAmount"] = json!("903");
    let quote = api
        .quote(serde_json::from_value(req).unwrap())
        .await
        .unwrap();
    assert_eq!(quote["routes"].as_array().unwrap().len(), 3);
    assert_eq!(quote["consumedIn"], "903");
    assert_eq!(quote["refund"], "0");
    // Six grid parts peak at 690. The finer integer allocation reaches 692.
    let swap = |x: u128| 997 * x * 1000 / (1_000_000 + 997 * x);
    let best = |parts: u128| {
        (0..=parts)
            .flat_map(|a| (a..=parts).map(move |b| (903 * a / parts, 903 * b / parts)))
            .map(|(a, b)| swap(a) + swap(b - a) + swap(903 - b))
            .max()
            .unwrap()
    };
    assert_eq!(best(6), 690);
    assert_eq!(best(903), 692);
    assert_eq!(quote["grossBuyAmount"], "692");
    assert_eq!(
        quote["quality"]["allocationSearch"]["selectedOutsideGrid"],
        true
    );
    assert_eq!(
        quote["quality"]["allocationSearch"]["exhaustiveWithinGrid"],
        true
    );
    assert_eq!(quote["quality"]["allocationSearch"]["maxSplits"], 3);
    assert_eq!(quote["quality"]["budgetExhausted"], false);
    // Gross mathematical output does not establish chain-fee-adjusted returns.
    assert!(quote["netBuyAmountEstimate"].is_null());
    assert_eq!(quote["verification"]["level"], "INDICATIVE");
}

#[tokio::test]
async fn pancake_v1_estimates_publish_both_amount_bounds_in_both_directions() {
    pancake_estimates_publish_both_amount_bounds_in_both_directions(
        "pancake-v1",
        "RETAINED_SUPPORTED_V2_PATHS_AT_SNAPSHOT",
    )
    .await;
}

#[tokio::test]
async fn pancake_v2_estimates_publish_both_amount_bounds_in_both_directions() {
    pancake_estimates_publish_both_amount_bounds_in_both_directions(
        "pancake-v2",
        "RETAINED_STANDARD_UNISWAP_V2_AND_PANCAKE_V2_PATHS_AT_SNAPSHOT",
    )
    .await;
}

async fn pancake_estimates_publish_both_amount_bounds_in_both_directions(
    protocol: &str,
    bound_scope: &str,
) {
    let api = Api::new(config()).unwrap();
    let mut snapshot = baseline();
    let mut pool = snapshot.pools.remove(0);
    let profile = xone_domain::protocols::protocol(protocol).unwrap();
    pool.protocol = protocol.into();
    pool.adapter_version = profile.adapter.into();
    let token0 = format!("0x{:040x}", 31);
    let token1 = format!("0x{:040x}", 32);
    pool.token0.clone_from(&token0);
    pool.token1.clone_from(&token1);
    pool.fee_numerator = profile.fee_numerator;
    pool.fee_denominator = profile.fee_denominator;
    let denominator = u64::from(profile.fee_denominator);
    let fee_factor = denominator - u64::from(profile.fee_numerator);
    pool.reserve1 = "2000000".parse().unwrap();
    pool.v2 = Some(xone_domain::protocols::V2State {
        swap: None,
        factory: format!("0x{:040x}", 4),
        code_sha256: "ab".repeat(32),
    });
    snapshot.reference.adapter_set_hash = xone_domain::hash(&[&pool.adapter_version]).unwrap();
    snapshot.pools = vec![pool];
    snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
    let chain = snapshot.reference.block.chain_key.clone();
    api.replica.install_baseline(snapshot).unwrap();
    let view = api.replica.view(&chain).unwrap();
    let policy = view.policy().unwrap();

    for (sell, buy, reserve_in, reserve_out) in [
        (&token0, &token1, 1_000_000u64, 2_000_000u64),
        (&token1, &token0, 2_000_000, 1_000_000),
    ] {
        let mut body = request();
        body["sellToken"] = json!(sell);
        body["buyToken"] = json!(buy);
        body.as_object_mut().unwrap().remove("caller");
        body.as_object_mut().unwrap().remove("recipient");
        let response = api
            .handler()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/quote")
                    .header("authorization", format!("Bearer {}", api.config.token))
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let quote: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        let after_fee = 10_003 * fee_factor;
        let output = after_fee * reserve_out / (reserve_in * denominator + after_fee);
        let limit = output;
        assert_eq!(quote["estimateOnly"], true);
        assert_eq!(quote["engineVersion"], policy.exact_in_engine);
        assert_eq!(quote["searchPolicyHash"], policy.search_policy_hash);
        assert_eq!(quote["economicPolicyHash"], policy.economic_policy_hash);
        assert_eq!(quote["grossBuyAmount"], output.to_string());
        let scope = &quote["quality"]["retainedAllocationScope"];
        assert_eq!(scope["pathCount"], 1);
        assert_eq!(scope["maxSplits"], 1);
        assert_eq!(scope["gridParts"], api.config.config.routing.split_parts);
        assert_eq!(
            scope["pathOrderSha256"],
            xone_domain::hash(&(
                "xone-retained-path-order/1",
                vec![&quote["routes"][0]["path"]["edges"]],
            ))
            .unwrap()
        );
        assert_eq!(
            quote["quality"]["objectiveBound"],
            json!({
                "scope": bound_scope,
                "objective": "GROSS_OUTPUT_UPPER_BOUND",
                "candidatePaths": 1,
                "limitAtoms": limit.to_string(),
                "gapAtoms": (limit - output).to_string(),
            })
        );

        body["kind"] = json!("EXACT_OUT");
        body.as_object_mut().unwrap().remove("sellAmount");
        body["buyAmount"] = json!(output.to_string());
        body["maxSellAmount"] = json!("20006");
        let response = api
            .handler()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/quote-exact-out")
                    .header("authorization", format!("Bearer {}", api.config.token))
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let quote: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        let numerator = reserve_in * output * denominator;
        let required = numerator / ((reserve_out - output) * fee_factor) + 1;
        let limit = numerator.div_ceil((reserve_out - output) * fee_factor);
        assert_eq!(quote["estimateOnly"], true);
        assert_eq!(quote["engineVersion"], policy.exact_out_engine);
        assert_eq!(quote["searchPolicyHash"], policy.search_policy_hash);
        assert_eq!(quote["economicPolicyHash"], policy.economic_policy_hash);
        assert_eq!(quote["requiredSellAmount"], required.to_string());
        let scope = &quote["quality"]["retainedAllocationScope"];
        assert_eq!(scope["pathCount"], 1);
        assert_eq!(
            scope["maxEvaluations"],
            api.config.config.routing.max_expansions
        );
        assert_eq!(
            scope["pathOrderSha256"],
            xone_domain::hash(&(
                "xone-retained-path-order/1",
                vec![&quote["routes"][0]["edges"]],
            ))
            .unwrap()
        );
        assert_eq!(
            quote["quality"]["objectiveBound"],
            json!({
                "scope": bound_scope,
                "objective": "REQUIRED_INPUT_LOWER_BOUND",
                "candidatePaths": 1,
                "limitAtoms": limit.to_string(),
                "gapAtoms": (required - limit).to_string(),
            })
        );
    }
}

#[tokio::test]
async fn normal_quotes_and_estimates_publish_retained_amount_bound_stops() {
    let mut cfg = config();
    cfg.config.routing.max_splits = 2;
    cfg.config.routing.split_parts = 32;
    cfg.config.routing.max_expansions = 20;
    cfg.config.api.quote_timeout_ms = 5_000;
    let api = Api::new(cfg).unwrap();
    let mut snapshot = baseline();
    snapshot.pools.truncate(2);
    let sell = format!("0x{:040x}", 31);
    let buy = format!("0x{:040x}", 32);
    for (pool, reserve) in snapshot.pools.iter_mut().zip(["2000", "1100"]) {
        pool.token0.clone_from(&sell);
        pool.token1.clone_from(&buy);
        pool.reserve0 = "1000".parse().unwrap();
        pool.reserve1 = reserve.parse().unwrap();
    }
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();
    for funded in [false, true] {
        for exact_out in [false, true] {
            let mut body = request();
            body["sellToken"] = json!(sell);
            body["buyToken"] = json!(buy);
            if funded {
                // The default request uses the two pair addresses as wallets.
                body["caller"] = json!(format!("0x{:040x}", 51));
                body["recipient"] = json!(format!("0x{:040x}", 52));
            } else {
                body.as_object_mut().unwrap().remove("caller");
                body.as_object_mut().unwrap().remove("recipient");
            }
            let endpoint = if exact_out {
                body["kind"] = json!("EXACT_OUT");
                body.as_object_mut().unwrap().remove("sellAmount");
                body["buyAmount"] = json!("181");
                body["maxSellAmount"] = json!("1000");
                "/v1/quote-exact-out"
            } else {
                body["sellAmount"] = json!("100");
                "/v1/quote"
            };
            let response = api
                .handler()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(endpoint)
                        .header("authorization", format!("Bearer {}", api.config.token))
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let quote: Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(status, StatusCode::OK, "{quote}");
            let search = &quote["quality"]["allocationSearch"];
            assert_eq!(search["stoppedAtAmountBound"], true, "{quote}");
            assert_eq!(search["evaluations"], 2);
            assert_eq!(search["exhaustiveWithinGrid"], false);
            let proof = &quote["quality"]["objectiveBound"];
            assert_eq!(proof["candidatePaths"], 2);
            assert_eq!(proof["limitAtoms"], if exact_out { "100" } else { "181" });
            assert_eq!(proof["gapAtoms"], "0");
        }
    }
}

#[tokio::test]
async fn graph_bound_covers_paths_discarded_by_the_candidate_limit() {
    use xone_domain::Amount;

    let mut cfg = config();
    cfg.config.routing.max_candidates = 1;
    let api = Api::new(cfg).unwrap();
    let mut snapshot = baseline();
    let pools = [
        (1_000_000u128, 1_000_000u128),
        (1_500_000, 1_505_000),
        (100, 150),
        (2_000_000, 2_000_000),
    ];
    let tokens = [(31, 32), (32, 33), (31, 33), (31, 33)];
    for ((pool, (reserve0, reserve1)), (token0, token1)) in
        snapshot.pools.iter_mut().zip(pools).zip(tokens)
    {
        pool.token0 = format!("0x{token0:040x}");
        pool.token1 = format!("0x{token1:040x}");
        pool.reserve0 = Amount(reserve0.into());
        pool.reserve1 = Amount(reserve1.into());
    }
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();

    let swap = |(rin, rout): (u128, u128), amount, exact_out| {
        if amount == 0 {
            return Some(0);
        }
        if exact_out {
            (amount < rout).then(|| 1 + rin * amount * 1000 / ((rout - amount) * 997))
        } else {
            let output = amount * 997 * rout / (rin * 1000 + amount * 997);
            (output > 0).then_some(output)
        }
    };
    let amount = 403u128;
    for exact_out in [false, true] {
        // Independent enumeration of all integer splits among two direct
        // paths and a third path with two disjoint hops.
        let possibilities =
            (0..=amount).flat_map(|via| (0..=amount - via).map(move |shallow| (via, shallow)));
        let values = possibilities.filter_map(|(via, shallow)| {
            let [first, second] = if exact_out {
                [pools[1], pools[0]]
            } else {
                [pools[0], pools[1]]
            };
            Some(
                swap(second, swap(first, via, exact_out)?, exact_out)?
                    + swap(pools[2], shallow, exact_out)?
                    + swap(pools[3], amount - via - shallow, exact_out)?,
            )
        });
        let true_optimum = if exact_out {
            values.min()
        } else {
            values.max()
        }
        .unwrap();
        for funded in [false, true] {
            let mut body = request();
            body["sellToken"] = json!(format!("0x{:040x}", 31));
            body["buyToken"] = json!(format!("0x{:040x}", 33));
            body["constraints"] = json!({"maxHops": 2});
            if funded {
                body["caller"] = json!(format!("0x{:040x}", 51));
                body["recipient"] = json!(format!("0x{:040x}", 52));
            } else {
                body.as_object_mut().unwrap().remove("caller");
                body.as_object_mut().unwrap().remove("recipient");
            }
            // Relax both deep routes to the better zero-size marginal rate.
            // Keep the shallow pool's curvature and round only the sum.
            let rate = 997u128 * 997 * 1505;
            let scale = 1000u128 * 1000 * 1500;
            let (uri, selected_key, expected_objective, limit) = if exact_out {
                body["kind"] = json!("EXACT_OUT");
                body.as_object_mut().unwrap().remove("sellAmount");
                body["buyAmount"] = json!(amount.to_string());
                body["maxSellAmount"] = json!("1000");
                (
                    "/v1/quote-exact-out",
                    "requiredSellAmount",
                    "REQUIRED_INPUT_LOWER_BOUND",
                    (0..150)
                        .map(|y| {
                            let d = (150 - y) * 997;
                            ((amount - y) * scale * d + 100_000 * y * rate).div_ceil(rate * d)
                        })
                        .min()
                        .unwrap(),
                )
            } else {
                body["sellAmount"] = json!(amount.to_string());
                (
                    "/v1/quote",
                    "grossBuyAmount",
                    "GROSS_OUTPUT_UPPER_BOUND",
                    (0..=amount)
                        .map(|x| {
                            let d = 100_000 + 997 * x;
                            ((amount - x) * rate * d + x * 149_550 * scale) / (scale * d)
                        })
                        .max()
                        .unwrap(),
                )
            };
            let response = api
                .handler()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("authorization", format!("Bearer {}", api.config.token))
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let quote: Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                status,
                StatusCode::OK,
                "funded={funded}, exact_out={exact_out}, response={quote}"
            );
            let selected: u128 = quote[selected_key].as_str().unwrap().parse().unwrap();
            assert_eq!(quote["quality"]["budgetExhausted"], true);
            assert_eq!(quote["quality"]["objectiveBound"]["candidatePaths"], 1);
            let gap = if exact_out {
                assert!(limit <= true_optimum && true_optimum < selected);
                selected - limit
            } else {
                assert!(selected < true_optimum && true_optimum <= limit);
                limit - selected
            };
            let bound = &quote["quality"]["graphObjectiveBound"];
            assert_eq!(
                bound["scope"],
                "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_V2_GRAPH"
            );
            assert_eq!(bound["objective"], expected_objective);
            assert_eq!(bound["candidatePaths"], 3);
            assert_eq!(bound["maxHops"], 2);
            assert_eq!(bound["examinedEdges"], 4);
            assert_eq!(bound["maxEnumeratedPaths"], bound["maxExaminedEdges"]);
            assert_eq!(bound["limitAtoms"], limit.to_string());
            assert_eq!(bound["gapAtoms"], gap.to_string());
        }
    }
}

#[tokio::test]
async fn allocation_work_limit_is_visible_even_when_candidate_search_finishes() {
    let mut cfg = config();
    cfg.config.routing.max_splits = 4;
    cfg.config.routing.max_expansions = 20;
    cfg.config.api.quote_timeout_ms = 5_000;
    let api = Api::new(cfg).unwrap();
    let mut snapshot = baseline();
    let mut parallel_pool = snapshot.pools[0].clone();
    parallel_pool.pool_id = "0x0000000000000000000000000000000000000005".into();
    snapshot.pools.push(parallel_pool);
    snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let quote = api
        .quote(serde_json::from_value(request()).unwrap())
        .await
        .unwrap();
    assert_eq!(quote["quality"]["allocationSearch"]["evaluations"], 20);
    assert_eq!(
        quote["quality"]["allocationSearch"]["exhaustiveWithinGrid"],
        false
    );
    assert_eq!(quote["quality"]["budgetExhausted"], true);
    assert_eq!(quote["consumedIn"], "10003");
    assert_eq!(quote["refund"], "0");
}

#[tokio::test]
async fn unsupported_math_and_token_behavior_are_excluded_from_public_candidate_scope() {
    let api = Api::new(config()).unwrap();
    let mut s = baseline();
    let original_ids = s.pools.iter().map(|p| json!(p.pool_id)).collect::<Vec<_>>();
    let mut unknown = s.pools[0].clone();
    unknown.pool_id = "unsupported-math-pool".into();
    unknown.protocol = "unknown-swap-math".into();
    unknown.adapter_version = "unknown-swap-math/1".into();
    unknown.validate().unwrap();
    let mut token = s.pools[0].clone();
    token.pool_id = "unsupported-token-pool".into();
    token.token_behavior = "simulation-only".into();
    token.validate().unwrap();
    s.pools.extend([unknown, token]);
    s.reference.scope_hash = xone_domain::scope_hash(&s.pools).unwrap();
    let mut adapters = s
        .pools
        .iter()
        .map(|p| p.adapter_version.clone())
        .collect::<Vec<_>>();
    adapters.sort();
    adapters.dedup();
    s.reference.adapter_set_hash = xone_domain::hash(&adapters).unwrap();
    api.replica.install_baseline(s).unwrap();
    let result = api
        .quote(serde_json::from_value(request()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        result["quality"]["candidateScope"],
        json!(original_ids),
        "unsupported source rows are not searchable physical edges"
    );
    assert_eq!(
        result["quality"]["excludedPools"]["unsupported-math-pool"],
        "PROTOCOL_MATH_UNSUPPORTED"
    );
    assert_eq!(
        result["quality"]["excludedPools"]["unsupported-token-pool"],
        "TOKEN_BEHAVIOR_UNSUPPORTED"
    );
    assert_eq!(result["consumedIn"], "10003");
    assert_eq!(result["refund"], "0");
}
