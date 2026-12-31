use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{hash, Amount, Snapshot};
use xone_quote_api::Api;
#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;
#[path = "support/full_graph_oracle.rs"]
mod full_graph_oracle;

async fn call(api: &Api, request: axum::http::request::Builder, body: Body) -> Value {
    let response = api
        .handler()
        .oneshot(
            request
                .header("authorization", format!("Bearer {}", api.config.token))
                .header("content-type", "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let result: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::OK, "{result}");
    result
}

#[tokio::test]
async fn truncated_search_appends_a_better_two_hop_quote_and_discloses_its_work() {
    let address = |n: usize| format!("0x{n:040x}");
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "explicit-search-policy-test-credential".into();
    config.config.api.quote_timeout_ms = 5000;
    let routing = &mut config.config.routing;
    routing.max_hops = 2;
    routing.max_candidates = 1;
    routing.max_expansions = 1;
    routing.max_allocation_evaluations = Some(4);
    routing.max_splits = 1;
    routing.split_parts = 1;
    let api = Api::new(config).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    // Both search directions exhaust the primary budget on pool 1. Pools 2
    // and 3 fill the same request at a better rate in two hops.
    snapshot.pools.truncate(3);
    for (i, (from, to, reserve)) in [(31, 33, 1_000_000u64), (31, 32, 1_000_000), (32, 33, 1_500_000)]
        .into_iter().enumerate()
    {
        let pool = &mut snapshot.pools[i];
        pool.pool_id = address(i + 1);
        pool.token0 = address(from);
        pool.token1 = address(to);
        pool.reserve0 = Amount(1_000_000u64.into());
        pool.reserve1 = Amount(reserve.into());
    }
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();
    for funded in [false, true] {
        for exact_out in [false, true] {
            let mut request = json!({
                "chainKey":"evm:31337", "sellToken":address(31), "buyToken":address(33),
                "verification":"FAST", "slippageBps":0,
            });
            if funded {
                request["caller"] = address(51).into();
                request["recipient"] = address(52).into();
            }
            let (uri, field, expected) = if exact_out {
                request["kind"] = "EXACT_OUT".into();
                request["buyAmount"] = "10000".into();
                request["maxSellAmount"] = "12000".into();
                ("/v1/quote-exact-out", "requiredSellAmount", "6799")
            } else {
                request["kind"] = "EXACT_IN".into();
                request["sellAmount"] = "10000".into();
                ("/v1/quote", "grossBuyAmount", "14618")
            };
            let quote = call(&api, Request::post(uri), Body::from(request.to_string())).await;
            assert_eq!(quote[field], expected, "{quote}");
            let route = &quote["routes"][0];
            let edges = if exact_out { &route["edges"] } else { &route["path"]["edges"] };
            assert_eq!(edges[0]["pool_id"], address(2));
            assert_eq!(edges[1]["pool_id"], address(3));
            let limits = &quote["searchPolicyLimits"]["supplement"];
            assert_eq!(limits, &json!({
                "maxLabelsPerTokenPerHop": xone_routing::MAX_SUPPLEMENT_LABELS,
                "maxBfsEdges": xone_routing::MAX_SUPPLEMENT_BFS_EDGES,
                "maxPrices": xone_routing::MAX_SUPPLEMENT_PRICES,
                "maxVerifications": xone_routing::MAX_SUPPLEMENT_VERIFICATIONS,
                "maxAddedCandidates": xone_routing::MAX_SUPPLEMENT_CANDIDATES,
                "remainingTimeDivisor": 4,
                "requestRemainingTimeDivisor": xone_routing::SUPPLEMENT_REQUEST_TIME_DIVISOR,
            }));
            let search = &quote["quality"]["candidateSearch"];
            assert_eq!(search["retainedPaths"], 2);
            assert_eq!(search["maxCandidates"], 1);
            assert_eq!(search["expansions"], 1);
            assert_eq!(search["searchWorkLimitHit"], true);
            let supplement = &search["supplement"];
            assert_eq!(supplement["ran"], true);
            assert_eq!(supplement["added"], 1);
            for count in ["bfsEdges", "prices", "verifications"] {
                assert!(supplement[count].as_u64().is_some_and(|n| n > 0), "{supplement}");
            }
            for flag in ["bfsLimitHit", "priceLimitHit", "verificationLimitHit",
                "candidateLimitHit", "deadlineHit", "traversalLimitHit"]
            {
                assert_eq!(supplement[flag], false, "{supplement}");
            }
        }
    }
}

async fn shared_pair_quote(
    exact_out: bool,
    shared_prefix: bool,
    reserves: [(u128, u128); 3],
    amount: u128,
    max_sell: u128,
    cap: usize,
) -> Value {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "explicit-search-policy-test-credential".into();
    cfg.config.api.quote_timeout_ms = 5000;
    cfg.config.routing.split_parts = 4;
    cfg.config.routing.max_splits = 2;
    cfg.config.routing.max_allocation_evaluations = Some(cap);
    let api = Api::new(cfg).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools.truncate(3);
    for (i, (x, y)) in reserves.into_iter().enumerate() {
        let pool = &mut snapshot.pools[i];
        let left = if (i == 2) == shared_prefix { 31 } else { 32 };
        pool.token0 = format!("0x{left:040x}");
        pool.token1 = format!("0x{:040x}", left + 1);
        pool.reserve0 = Amount(x.into());
        pool.reserve1 = Amount(y.into());
    }
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();
    let mut request = json!({
        "chainKey":"evm:31337", "sellToken":format!("0x{:040x}",31),
        "buyToken":format!("0x{:040x}",33),"verification":"FAST","slippageBps":50,
    });
    let uri = if exact_out {
        request["kind"] = json!("EXACT_OUT");
        request["buyAmount"] = json!(amount.to_string());
        request["maxSellAmount"] = json!(max_sell.to_string());
        "/v1/quote-exact-out"
    } else {
        request["kind"] = json!("EXACT_IN");
        request["sellAmount"] = json!(amount.to_string());
        "/v1/quote"
    };
    call(&api, Request::post(uri), Body::from(request.to_string())).await
}

#[tokio::test]
async fn http_large_shared_curves_reach_proportional_split_under_a_tight_budget() {
    // 18-decimal V2 pools. The independent branches have a 1:2 reserve ratio.
    // For a shared leg on the specified side the 1:2 split applies to the
    // intermediate amount. Replay the first fill, then use updated reserves
    // and the exact remainder of 60 on the other branch (0.3% V2 fees).
    const UNIT: u128 = 1_000_000_000_000_000_000;
    let reserves = [100, 200, 1000].map(|r| (r * UNIT, r * UNIT));
    for (exact_out, shared_prefix, attainable) in [
        (false, false, 47_368_380_751_072_535_892u128),
        (true, true, 81_593_881_028_761_049_341),
        // First input 19_232_988_421_740_970_112 through the smaller branch.
        (false, true, 47_384_144_586_120_702_487),
        // First output 40_816_326_530_612_244_898 through the larger branch.
        (true, false, 81_640_405_181_871_532_328),
    ] {
        let quote =
            shared_pair_quote(exact_out, shared_prefix, reserves, 60 * UNIT, 100 * UNIT, 16).await;
        let search = &quote["quality"]["allocationSearch"];
        assert_eq!(search["maxEvaluations"], 16);
        assert!(search["evaluations"].as_u64().unwrap() <= 16, "{search}");
        assert_eq!(search["exhaustiveWithinGrid"], true, "{search}");
        assert_eq!(search["selectedOutsideGrid"], true, "{search}");
        let (field, shard) = if exact_out {
            ("requiredSellAmount", "amount_out")
        } else {
            ("grossBuyAmount", "amount_in")
        };
        let amount = quote[field].as_str().unwrap().parse::<u128>().unwrap();
        if exact_out {
            assert!(amount <= attainable, "{amount} > {attainable}");
        } else {
            assert!(amount >= attainable, "{amount} < {attainable}");
        }
        let routes = quote["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        let assigned = routes.iter().map(|r| r[shard].as_str().unwrap().parse::<u128>().unwrap());
        assert_eq!(assigned.sum::<u128>(), 60 * UNIT);
    }
}

#[tokio::test]
async fn http_replays_two_shared_routes_beyond_the_four_part_grid() {
    // Synthetic V2 curves. The best four-part quotes are 100 out and 53 in.
    // The unique integer winners use 11+42 inputs and 47+6 output targets.
    for (exact_out, reserves, expected) in [
        (false, [(538, 701), (526, 788), (467, 760)], "101"),
        (true, [(300, 336), (501, 441), (650, 761)], "52"),
    ] {
        // Two singles plus 52 positive integer splits in both orders.
        // Both limits complete the eight grid plans, only 106 finishes refinement.
        for cap in [105, 106] {
            let quote = shared_pair_quote(exact_out, exact_out, reserves, 53, 1000, cap).await;
            assert_eq!(quote["estimateOnly"], true);
            let quality = &quote["quality"];
            let search = &quality["allocationSearch"];
            let cut = cap < 106;
            assert_eq!(search["evaluations"], cap, "{search}");
            assert_eq!(search["offGridEvaluations"], cap - 8, "{search}");
            assert_eq!(search["exhaustiveWithinGrid"], true, "{search}");
            assert_eq!(search["allocationLimitHit"], cut, "{search}");
            assert_eq!(search["budgetExhausted"], cut, "{search}");
            assert_eq!(quality["budgetExhausted"], cut, "{quality}");
            let reasons = if cut {
                json!(["ALLOCATION_LIMIT"])
            } else {
                json!([])
            };
            assert_eq!(quality["budgetReasons"], reasons, "{quality}");
            assert_eq!(quality["optimalityClaim"], "HEURISTIC_WITHIN_SCOPE");
            if !cut {
                let field = if exact_out {
                    "requiredSellAmount"
                } else {
                    "grossBuyAmount"
                };
                assert_eq!(quote[field], expected, "{search}");
                assert_eq!(search["selectedOutsideGrid"], true);
            }
        }
    }
}

#[tokio::test]
async fn http_shared_three_path_plans_distinguish_grid_completion_from_integer_budget() {
    // Three branches share pool 3 first for ExactIn and last for ExactOut.
    // Independent integer enumeration: 3 singles + 6*16 pairs + 6*C(16,2) triples.
    // The four-part grid alone yields 30 out or 14 in, respectively.
    let address = |n: usize| format!("0x{n:040x}");
    for (exact_out, reserves, winner, amount) in [
        (
            false,
            [(47u64, 78u64), (25, 55), (50, 88), (180, 248)],
            [(0, "3"), (2, "8"), (1, "6")],
            "32",
        ),
        (
            true,
            [(50, 109), (29, 81), (56, 116), (236, 171)],
            [(0, "4"), (1, "12"), (2, "1")],
            "13",
        ),
    ] {
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        for (i, (x, y)) in reserves.into_iter().enumerate() {
            let pool = &mut snapshot.pools[i];
            let left = if (i == 3) != exact_out { 31 } else { 32 };
            pool.token0 = address(left);
            pool.token1 = address(left + 1);
            pool.reserve0 = Amount(x.into());
            pool.reserve1 = Amount(y.into());
        }
        bound_v2_snapshot::bind(&mut snapshot);
        let mut request = json!({
            "chainKey":"evm:31337", "sellToken":address(31), "buyToken":address(33),
            "caller":address(51), "recipient":address(52), "verification":"FAST","slippageBps":0,
        });
        let (uri, field) = if exact_out {
            request["kind"] = json!("EXACT_OUT");
            request["buyAmount"] = json!("17");
            request["maxSellAmount"] = json!("1000");
            ("/v1/quote-exact-out", "requiredSellAmount")
        } else {
            request["kind"] = json!("EXACT_IN");
            request["sellAmount"] = json!("17");
            ("/v1/quote", "grossBuyAmount")
        };
        for cap in [100, 1500] {
            let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
            cfg.token = "explicit-search-policy-test-credential".into();
            cfg.config.api.quote_timeout_ms = 10000;
            cfg.config.routing.split_parts = 4;
            cfg.config.routing.max_splits = 3;
            cfg.config.routing.max_allocation_evaluations = Some(cap);
            let api = Api::new(cfg).unwrap();
            api.replica.install_baseline(snapshot.clone()).unwrap();
            let quote = call(&api, Request::post(uri), Body::from(request.to_string())).await;
            let id = quote["quoteId"].as_str().unwrap();
            let evidence = call(
                &api,
                Request::get(format!("/internal/quotes/{id}/evidence")),
                Body::empty(),
            )
            .await;
            let plan = &evidence["execution_plan"];
            assert_eq!(plan["context"]["caller"], request["caller"]);
            assert_eq!(plan["context"]["recipient"], request["recipient"]);
            assert_eq!(plan["plan_hash"], quote["planHash"]);
            assert_eq!(plan["allocation"]["routes"], quote["routes"]);
            let quality = &quote["quality"];
            let search = &quality["allocationSearch"];
            assert_eq!(quality["candidateSearch"]["retainedPaths"], 3);
            assert_eq!(search["gridPlanCountLowerBound"], 39);
            assert_eq!(search["gridPlanCountExact"], true);
            assert_eq!(search["exhaustiveWithinGrid"], true, "{search}");
            assert_eq!(search["maxEvaluations"], cap);
            assert_eq!(search["evaluations"], cap.min(819), "{search}");
            assert_eq!(search["offGridEvaluations"], cap.min(819) - 39, "{search}");
            assert_eq!(search["budgetExhausted"], cap < 819, "{search}");
            assert_eq!(
                quality["budgetReasons"].as_array().unwrap().iter()
                    .any(|reason| reason == "ALLOCATION_LIMIT"),
                cap < 819,
                "{quality}"
            );
            if cap < 819 {
                assert_eq!(quality["budgetExhausted"], true);
                assert!(search["offGridPending"].as_u64().unwrap() > 0);
                continue;
            }
            assert!(search.get("offGridPending").is_none());
            assert_eq!(search["selectedOutsideGrid"], true);
            assert_eq!(quote[field], amount);
            let routes = quote["routes"].as_array().unwrap();
            assert_eq!(routes.len(), 3);
            for (route, (branch, shard)) in routes.iter().zip(winner) {
                let (edge, actual) = if exact_out {
                    (&route["edges"][0], &route["amount_out"])
                } else {
                    (&route["path"]["edges"][1], &route["amount_in"])
                };
                assert_eq!(edge["pool_id"], snapshot.pools[branch].pool_id);
                assert_eq!(actual, shard);
            }
        }
    }
}

#[tokio::test]
async fn tight_candidate_limit_keeps_the_full_direct_route_alongside_the_best_two_hop_fill() {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "explicit-search-policy-test-credential".into();
    cfg.config.api.quote_timeout_ms = 5000;
    cfg.config.routing.max_hops = 2;
    cfg.config.routing.max_candidates = 2;
    cfg.config.routing.max_splits = 1;
    cfg.config.routing.split_parts = 1;
    let api = Api::new(cfg).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let address = |n: usize| format!("0x{n:040x}");
    // Both two-hop paths beat the direct pair at the requested amount.
    // Only the best one and the direct alternative fit the retained set.
    let pool = snapshot.pools[0].clone();
    snapshot.pools = [
        (31, 32, 1_000_000u64),
        (32, 34, 1_018_000),
        (31, 33, 1_000_000),
        (33, 34, 1_016_000),
        (31, 34, 1_000_000),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (a, b, reserve))| {
        let mut pool = pool.clone();
        pool.pool_id = address(i + 1);
        pool.token0 = address(a);
        pool.token1 = address(b);
        pool.reserve0 = Amount(1_000_000u64.into());
        pool.reserve1 = Amount(reserve.into());
        pool
    })
    .collect();
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();
    for exact_out in [false, true] {
        let mut request = json!({
            "chainKey":"evm:31337", "sellToken":address(31), "buyToken":address(34),
            "caller":address(51), "recipient":address(52), "verification":"FAST","slippageBps":0,
        });
        let (uri, strategy, field, amount) = if exact_out {
            request["kind"] = json!("EXACT_OUT");
            request["buyAmount"] = json!("10000");
            request["maxSellAmount"] = json!("11000");
            ("/v1/quote-exact-out", "REVERSE_TOKEN_BEAM_V72", "requiredSellAmount", "10082")
        } else {
            request["kind"] = json!("EXACT_IN");
            request["sellAmount"] = json!("10000");
            ("/v1/quote", "FORWARD_TOKEN_BEAM_V47", "grossBuyAmount", "9920")
        };
        let quote = call(&api, Request::post(uri), Body::from(request.to_string())).await;
        assert_eq!(quote[field], amount);
        let quality = &quote["quality"];
        let paths = quality["retainedAllocationPaths"].as_array().unwrap();
        let pool_paths: Vec<Vec<_>> = paths.iter().map(|path| {
            path.as_array().unwrap().iter().map(|edge| edge["pool_id"].as_str().unwrap().to_owned()).collect()
        }).collect();
        assert_eq!(pool_paths.len(), 2);
        assert!(pool_paths.contains(&vec![address(1), address(2)]), "{pool_paths:?}");
        assert!(pool_paths.contains(&vec![address(5)]), "{pool_paths:?}");
        assert_eq!(quality["candidateSearch"]["strategy"], strategy);
        assert_eq!(quality["candidateSearch"]["candidateLimitDropped"], 1);
        assert_eq!(quality["budgetExhausted"], true);
        assert!(quality["budgetReasons"].as_array().unwrap().contains(&json!("CANDIDATE_LIMIT")));
        assert_eq!(quality["retainedAllocationScope"]["pathOrderSha256"],
                   hash(&("xone-retained-path-order/1", paths)).unwrap());
    }
}

#[tokio::test]
async fn funded_quotes_disclose_capped_path_counts_without_a_simulator() {
    let address = |n: usize| format!("0x{n:040x}");
    for count in [32usize, 34] {
        let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        cfg.token = "explicit-search-policy-test-credential".into();
        cfg.config.api.quote_timeout_ms = 5000;
        cfg.config.routing.max_candidates = 1;
        cfg.config.routing.max_hops = 1;
        cfg.config.routing.max_splits = 1;
        cfg.config.routing.split_parts = 1;
        cfg.config.routing.max_pools_per_hop = None;
        cfg.config.routing.max_expansions = 1024;
        let api = Api::new(cfg).unwrap();
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let mut pool = snapshot.pools[0].clone();
        pool.token0 = address(31);
        pool.token1 = address(32);
        pool.reserve0 = Amount(1_000_000u64.into());
        pool.reserve1 = pool.reserve0.clone();
        snapshot.pools = (0..count)
            .map(|i| {
                let mut path = pool.clone();
                path.pool_id = address(100 + i);
                path
            })
            .collect();
        bound_v2_snapshot::bind(&mut snapshot);
        api.replica.install_baseline(snapshot).unwrap();
        for exact_out in [false, true] {
            let mut request = json!({
                "chainKey":"evm:31337", "sellToken":address(31), "buyToken":address(32),
                "caller":address(51), "recipient":address(52), "verification":"FAST","slippageBps":0,
            });
            let uri = if exact_out {
                request["kind"] = "EXACT_OUT".into();
                request["buyAmount"] = "100".into();
                request["maxSellAmount"] = "1000".into();
                "/v1/quote-exact-out"
            } else {
                request["kind"] = "EXACT_IN".into();
                request["sellAmount"] = "100".into();
                "/v1/quote"
            };
            let quote = call(&api, Request::post(uri), Body::from(request.to_string())).await;
            let quality = &quote["quality"];
            let probe = &quality["candidateSearch"]["executionFeePruning"];
            assert_eq!(probe["reason"], "NO_COMPARABLE_EXECUTION_MODEL");
            assert_eq!(probe["paths"], count.min(33));
            assert_eq!(probe["pathsLowerBound"], count > 32);
            assert_eq!(probe["simulationAttempts"], 0);
            assert_eq!(probe["retryable"], false);
            let reasons = quality["budgetReasons"].as_array().unwrap();
            assert!(reasons.contains(&json!("CANDIDATE_LIMIT")));
            assert!(!reasons.contains(&json!("FEE_PROBE_PATH_LIMIT")));
        }
    }
}

#[tokio::test]
async fn quotes_and_estimates_publish_the_same_policy_and_effective_request_limits() {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "explicit-search-policy-test-credential".into();
    config.config.api.quote_timeout_ms = 5000;
    config.config.routing.max_candidates = 1;
    config.config.routing.max_allocation_evaluations = Some(7);
    let api = Api::new(config).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let sell = format!("0x{:040x}", 31);
    let buy = format!("0x{:040x}", 32);
    snapshot.pools.truncate(2);
    for pool in &mut snapshot.pools {
        pool.token0.clone_from(&sell);
        pool.token1.clone_from(&buy);
    }
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();

    let mut digest = None;
    for exact_out in [false, true] {
        let mut hashes = Vec::new();
        for funded in [false, true] {
            for hops in [1, 2] {
                let mut request = json!({
                    "chainKey":"evm:31337", "sellToken":sell, "buyToken":buy,
                    "verification":"FAST", "slippageBps":50, "constraints":{"maxHops":hops},
                });
                if funded {
                    request["caller"] = format!("0x{:040x}", 51).into();
                    request["recipient"] = format!("0x{:040x}", 52).into();
                }
                let quote = if exact_out {
                    request["kind"] = "EXACT_OUT".into();
                    request["buyAmount"] = "100".into();
                    request["maxSellAmount"] = "1000".into();
                    api.quote_exact_out(serde_json::from_value(request).unwrap())
                        .await
                } else {
                    request["kind"] = "EXACT_IN".into();
                    request["sellAmount"] = "100".into();
                    api.quote(serde_json::from_value(request).unwrap()).await
                }
                .unwrap();
                let limits = &quote["searchPolicyLimits"];
                assert_eq!(limits["policyVersion"], "quote-search-policy/223");
                assert_eq!(
                    limits["splitEvaluationPolicy"],
                    "RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V39"
                );
                assert_eq!(limits["multiAssetPoolSlotPolicy"], "ONE_SLOT_PER_PHYSICAL_POOL_PER_PREFIX");
                assert_eq!(
                    limits["candidateSimulationBudgetScope"],
                    "REQUEST_ACROSS_REFRESH_ORDINARY_AND_SHARED_OP_TEMPLATES_SEPARATE"
                );
                assert_eq!(limits["exactInSharedTripleRefinement"], json!({
                    "scope": "THREE_SPLIT_ELIGIBLE_PATHS_WITH_SHARED_STATE_ABOVE_INTEGER_PLAN_LIMIT",
                    "policy": "NEAR_THIRDS_AND_TWO_QUARTERS_PLUS_ONE_ALL_ORDERS_AFTER_COMPLETE_GRID",
                    "maxOrderAtoms": 128, "maxIntegerPlans": 4096, "maxProposals": 36,
                }));
                assert_eq!(limits["sharedTripleNeighborhood"], json!({
                    "policy": "NEAREST_THIRD_FIRST_TWO_ALL_ORDERS_AFTER_COMPLETE_GRID",
                    "maxOrderAtoms": 128, "maxIntegerPlans": 4096, "radiusAtoms": 3,
                    "maxProposals": 294, "exactIn": true, "exactOut": true,
                }));
                assert_eq!(limits["sharedTripleReserveSeeds"], json!({
                    "policy": "UNISWAP_V2_COMPLETE_AGGREGATE_PRIOR_FLOW_BEST_PER_ORDER",
                    "maxOrderAtoms": 128, "maxHops": 3, "maxEstimates": 48006,
                    "maxProposals": 6, "minRemainingEvaluations": 6,
                    "exactIn": true, "exactOut": true,
                }));
                assert_eq!(limits["sharedPairReserveSeeds"], json!({
                    "policy": "UNISWAP_V2_COMPLETE_ORDERED_PAIR_BEST_PER_ORDER",
                    "maxOrderAtoms": 128, "maxHops": 3, "maxEstimates": 762,
                    "maxProposals": 6, "minRemainingEvaluations": 12,
                    "exactIn": true, "exactOut": true,
                }));
                assert_eq!(limits["minIntermediateDegree"], 3);
                if !funded {
                    let probe = &quote["quality"]["candidateSearch"]["executionFeePruning"];
                    assert_eq!(probe["reason"], "NOT_PROBED");
                    assert_eq!(probe["objective"], "GROSS_AMOUNT");
                    assert_eq!(probe["paths"], 0);
                    assert_eq!(probe["pathsLowerBound"], false);
                    assert_eq!(probe["simulationAttempts"], 0);
                    assert_eq!(probe["retryable"], false);
                    assert_eq!(probe["observations"], json!([]));
                    let unit = if exact_out { "SELL_TOKEN_ATOMS" } else { "BUY_TOKEN_ATOMS" };
                    assert_eq!(probe["feeUnit"], unit);
                }
                assert_eq!(limits["maxFeeProbePaths"], 32);
                assert_eq!(limits["feeProbePlanDivisor"], 2);
                assert_eq!(limits["feeProbeTimeDivisor"], 4);
                assert_eq!(limits["maxIndependentGridParts"], 32);
                assert_eq!(limits["minIndependentGridEvaluations"], 3);
                assert_eq!(limits["independentGridAdmissionEvaluationDivisor"], 2);
                assert_eq!(limits["v3ActiveSharedSplit"], json!({
                    "scope": "SHARED_PREFIX_OR_SUFFIX_WITH_UNISWAP_V3_OR_PANCAKE_V3",
                    "policy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_BOTH_ORDERS_AND_NEIGHBORS_THEN_RESERVE_BOUND",
                    "maxPairs": 4, "maxProposalsPerPair": 4,
                }));
                assert_eq!(limits["v3ActiveRouteSplit"], json!({
                    "scope": "INDEPENDENT_ROUTES_WITH_UNISWAP_V3_OR_PANCAKE_V3_EXCEPT_DIRECT_V3_PAIR",
                    "policy": "ACTIVE_LIQUIDITY_COMPOSED_CURVES_THEN_RESERVE_BOUND",
                    "maxRoutes": 32, "maxProposalsPerSubset": 2,
                }));
                assert_eq!(limits["baseMixedV3Split"], json!({
                    "scope": "BASE_SLIPSTREAM_CONTEXT_UNISWAP_V3_DIRECT_PAIR",
                    "policy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_WITH_ORDERED_REPLAY",
                    "maxLegs": 32, "maxPairs": 32, "maxBoundariesPerPair": 4,
                    "maxProposalsPerPair": 2,
                }));
                assert_eq!(limits["candidatePairProbePolicy"],
                    "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES");
                assert_eq!(limits["v3FeeRounding"], json!({
                    "scope": "INDEPENDENT_SINGLE_HOP_UNISWAP_V3_PANCAKE_V3_PAIR",
                    "policy": "ACTIVE_LIQUIDITY_INPUT_FEE_BOUNDARIES_WITH_ORDERED_REPLAY",
                    "centerPolicy": "ACTIVE_LIQUIDITY_EQUAL_MARGINAL_THEN_RESERVE_BOUND",
                    "maxActiveCentersPerPair": 1,
                    "maxBoundariesPerPair": 4, "maxProposalsPerPair": 2,
                }));
                assert_eq!(limits["singleRouteCostSeedOrder"],
                    "BOUNDED_FEES_RESERVE_BEST_FUNDABLE_FULL_DIRECT_AFTER_GROSS_LEADER");
                assert_eq!(limits["finalCandidateRetentionPolicy"],
                    "FULL_COST_GROSS_SPLIT_DIRECT_THEN_STABLE_CONNECTED_AND_SHARED_V2");
                assert_eq!(limits["sharedV2BranchSearch"], json!({
                    "maxEvaluations":256, "largeBranchParts":32
                }));
                assert_eq!(limits["sharedV2BranchTripleSeed"], json!({
                    "maxAtoms":128, "maxBranchHops":2, "maxEstimates":8001, "maxProposals":1,
                    "maxExactOutAtoms":512, "maxExactOutEstimates":130305
                }));
                assert_eq!(limits["sharedV2DagIntegerSearch"]["maxReplays"], 64);
                assert_eq!(limits["sharedV2DagRefinement"], json!({
                    "maxReplays":32, "policy":"CURVE_SEEDED_ROUND_ROBIN_ADAPTIVE_INTEGER_TRANSFERS"
                }));
                let seeds = &limits["sharedCurveSeeds"];
                assert_eq!(seeds["minAmountExclusive"], 128);
                assert_eq!(seeds["maxPairs"], 4);
                assert_eq!(seeds["maxProposalsPerPair"], 8);
                assert_eq!(seeds["exactIn"], "SHARED_SUFFIX");
                assert_eq!(seeds["exactOut"], "SHARED_PREFIX");
                assert_eq!(seeds["mapped"]["exactIn"], "SHARED_PREFIX");
                assert_eq!(seeds["mapped"]["exactOut"], "SHARED_SUFFIX");
                assert_eq!(seeds["mapped"]["pairBudget"], "REMAINING_AFTER_DIRECT_BRANCH_SPLITS");
                assert_eq!(limits["maxSharedTwoPathRefinementAtoms"], 128);
                assert_eq!(limits["maxSharedIntegerPlans"], 4096);
                assert_eq!(limits["offGridPendingScope"], "QUEUED_UNEVALUATED_PLANS_ONLY");
                assert_eq!(limits["maxHops"], api.config.config.routing.max_hops);
                assert_eq!(limits["maxAllocationEvaluations"], 7);
                assert_eq!(
                    limits["remainingTimeReserveDivisors"],
                    json!({
                        "candidateRefinement":2, "allocationRefinement":4, "optionalEvidence":2,
                    })
                );
                assert_eq!(
                    limits["feeTopologySeed"]["attemptExclusions"],
                    json!(["SHARED_BASIS_ONLY", "ZERO_FEE_BOUND_DOMINATED"])
                );
                let mut policy = json!({
                    "version":limits["policyVersion"], "economicPolicyHash":quote["economicPolicyHash"],
                    "limits":limits, "exactInStrategy":xone_routing::EXACT_IN_SEARCH_STRATEGY,
                    "exactOutStrategy":xone_routing::exact_out::SEARCH_STRATEGY,
                });
                let expected = hash(&policy).unwrap();
                assert_eq!(quote["searchPolicyHash"], expected);
                policy["limits"]["splitEvaluationPolicy"] =
                    "RESERVE_GRID_AND_OFF_GRID_EVALUATIONS_V38".into();
                assert_ne!(quote["searchPolicyHash"], hash(&policy).unwrap());
                assert_eq!(*digest.get_or_insert(expected.clone()), expected);
                let quality = &quote["quality"];
                assert_eq!(quality["candidateSearch"]["maxHops"], hops);
                assert_eq!(quality["candidateSearch"]["budgetExhausted"], true);
                assert_eq!(quality["budgetExhausted"], true);
                assert_eq!(quality["candidateSearch"]["candidateLimitDropped"], 1);
                assert_eq!(quality["budgetReasons"][0], "CANDIDATE_LIMIT", "{quality}");
                assert_eq!(quality["allocationSearch"]["maxEvaluations"], 7);
                if funded {
                    assert!(quality["sharedRefinementDeadlineHit"].is_boolean());
                    for flow in ["sharedPrefix", "sharedSuffix", "sharedDag"] {
                        assert!(quality["sharedSearch"][flow]["attempts"].is_u64());
                    }
                    hashes.push(quote["requestHash"].as_str().unwrap().to_owned());
                } else {
                    assert_eq!(quote["estimateOnly"], true);
                    assert!(quality.get("sharedRefinementDeadlineHit").is_none());
                    assert!(quality.get("sharedSearch").is_none());
                }
            }
        }
        assert_ne!(hashes[0], hashes[1]);
    }
}
