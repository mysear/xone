use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, Amount, Pool, Snapshot};
use xone_quote_api::Api;
fn setup(f: &Value, index: usize) -> (Api, Snapshot) {
    let mut c = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    c.token = "meteora-http-local-test".into();
    c.config.chains[1].key = "solana:mainnet-beta".into();
    c.config.routing.max_state_age_ms = 315_360_000_000;
    c.config.api.quote_timeout_ms = 30000;
    c.config.routing.max_splits = 1;
    c.config.routing.split_parts = 4;
    let api = Api::new(c).unwrap();
    let p: Pool = serde_json::from_value(f["cases"][index]["steps"][0]["pool"].clone()).unwrap();
    let m = p.meteora.as_ref().unwrap();
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    s.reference.block.chain_key = p.chain_key.clone();
    s.reference.block.number_or_slot = m.slot;
    s.reference.block.timestamp_ms = m.timestamp * 1000;
    s.reference.block.hash = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d".into();
    s.reference.block.parent_hash = "6JdEP7ezaY73fdFvpsTFhtPnvNEBe2UP6r47gMajzs2n".into();
    s.reference.owner_service = "chain-parser-rust".into();
    s.pools = vec![p];
    s.source = "CONTROLLED_RETAINED_SBF_MM_BANK".into();
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    s.reference.adapter_set_hash = hash(&vec![s.pools[0].adapter_version.clone()]).unwrap();
    api.replica.install_baseline(s.clone()).unwrap();
    (api, s)
}
async fn call(api: &Api, url: &str, body: Value) -> (StatusCode, Value) {
    let r = api
        .handler()
        .oneshot(
            Request::builder()
                .method(if url.contains("/evidence") || url == "/v1/quote-options" {
                    "GET"
                } else {
                    "POST"
                })
                .uri(url)
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = r.status();
    let value = serde_json::from_slice(&to_bytes(r.into_body(), 4 << 20).await.unwrap()).unwrap();
    (status, value)
}
#[tokio::test]
async fn extended_dlmm_profiles_http_use_original_net_credits_and_complete_amounts() {
    for (file, expected) in [
        ("meteora-bitmap.json", 34usize),
        ("meteora-rewards.json", 120),
        ("meteora-orders.json", 64),
        ("meteora-orders-exact-out.json", 161),
        ("meteora-token2022.json", 80),
    ] {
        let f: Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../test/contracts")
                    .join(file),
            )
            .unwrap(),
        )
        .unwrap();
        let mut full = 0;
        let mut fallback_success = 0;
        let mut still_rejected = 0;
        for (index, c) in f["cases"].as_array().unwrap().iter().enumerate() {
            let step = &c["steps"][0];
            let (api, s) = setup(&f, index);
            let p = &s.pools[0];
            let zero = c["zero_for_one"].as_bool().unwrap();
            let exact = c["exact_out"].as_bool().unwrap();
            let mut req = json!({"chainKey":p.chain_key,"kind":if exact{"EXACT_OUT"}else{"EXACT_IN"},"sellToken":if zero{&p.token0}else{&p.token1},"buyToken":if zero{&p.token1}else{&p.token0},"caller":"9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso","recipient":"HBjwLMmNpKkXR2w2qoyG6TUXeFC4r6DREQs1n3bYLj3S","slippageBps":50,"verification":"FAST"});
            let path = if exact {
                req["buyAmount"] = step["amount"].clone();
                req["maxSellAmount"] = json!("1000000000000000");
                "/v1/quote-exact-out"
            } else {
                req["sellAmount"] = step["amount"].clone();
                "/v1/quote"
            };
            let (status, q) = call(&api, path, req.clone()).await;
            let fallback = file == "meteora-orders-exact-out.json"
                && exact
                && step["passed"] == false
                && status == StatusCode::OK;
            if step["passed"] == false {
                if !fallback {
                    assert_ne!(status, StatusCode::OK, "{file} {index} accepted");
                    if file == "meteora-orders-exact-out.json" {
                        still_rejected += 1;
                    }
                    continue;
                }
                // The original chain result rejected ExactOut for this case.
                // The API response is accepted only because it is an explicit
                // ExactIn fallback with a minimum-output constraint.
                fallback_success += 1;
                let target: Amount = serde_json::from_value(step["amount"].clone()).unwrap();
                let gross: Amount = serde_json::from_value(q["grossBuyAmount"].clone()).unwrap();
                let consumed: Amount = serde_json::from_value(q["consumedIn"].clone()).unwrap();
                assert!(gross.0 >= target.0, "{file} {index}");
                let replay = xone_protocol_math::quote_exact_in(p, &consumed, zero)
                    .unwrap_or_else(|error| panic!("{file} {index} replay {error}"));
                assert_eq!(replay.amount_out, gross, "{file} {index}");
                assert!(consumed.0 > 0u8.into());
                match xone_protocol_math::quote_exact_in(
                    p,
                    &Amount((&consumed.0 - 1u8).into()),
                    zero,
                ) {
                    Ok(previous) => assert!(previous.amount_out.0 < target.0, "{file} {index}"),
                    Err(_) => {}
                }
                assert_eq!(q["routes"][0]["target_output"], step["amount"]);
            }
            assert_eq!(status, StatusCode::OK, "{file} {index} {q}");
            if !fallback {
                assert_eq!(q["grossBuyAmount"], step["actual_output"]);
                assert_eq!(q["consumedIn"], step["actual_input"]);
            }
            let bound = &q["quality"]["objectiveBound"];
            assert_eq!(
                bound["scope"], "RETAINED_SUPPORTED_PATHS_INCLUDING_METEORA_DLMM_AT_SNAPSHOT",
                "{file} {index}"
            );
            assert_eq!(bound["candidatePaths"], 1);
            let limit: Amount = serde_json::from_value(bound["limitAtoms"].clone()).unwrap();
            let gap = if exact {
                assert_eq!(bound["objective"], "REQUIRED_INPUT_LOWER_BOUND");
                let input: Amount = if fallback {
                    serde_json::from_value(q["consumedIn"].clone()).unwrap()
                } else {
                    serde_json::from_value(step["actual_input"].clone()).unwrap()
                };
                assert!(limit.0 <= input.0, "{file} {index}");
                input.0 - limit.0
            } else {
                assert_eq!(bound["objective"], "GROSS_OUTPUT_UPPER_BOUND");
                let output: Amount = serde_json::from_value(step["actual_output"].clone()).unwrap();
                assert!(limit.0 >= output.0, "{file} {index}");
                limit.0 - output.0
            };
            assert_eq!(bound["gapAtoms"], gap.to_string());
            let mut estimate_request = req.clone();
            let estimate_fields = estimate_request.as_object_mut().unwrap();
            estimate_fields.remove("caller");
            estimate_fields.remove("recipient");
            let (status, estimate) = call(&api, path, estimate_request).await;
            assert_eq!(status, StatusCode::OK, "{file} {index} {estimate}");
            assert_eq!(estimate["estimateOnly"], true);
            if fallback {
                assert_eq!(estimate["grossBuyAmount"], q["grossBuyAmount"]);
            } else {
                assert_eq!(estimate["grossBuyAmount"], step["actual_output"]);
            }
            assert_eq!(estimate["quality"]["objectiveBound"], *bound);
            let (_, e) = call(
                &api,
                &format!(
                    "/internal/quotes/{}/evidence",
                    q["quoteId"].as_str().unwrap()
                ),
                Value::Null,
            )
            .await;
            if exact {
                let p: xone_execution_plan::exact_out::ExactOutPlan =
                    serde_json::from_value(e["execution_plan"].clone()).unwrap();
                xone_execution_plan::exact_out::verify(&p).unwrap();
                let mut bad = req.clone();
                let consumed_in = if file == "meteora-orders-exact-out.json"
                    && step["passed"] == false
                {
                    q["consumedIn"].as_str().unwrap().parse::<u64>().unwrap()
                } else {
                    step["actual_input"].as_str().unwrap().parse::<u64>().unwrap()
                };
                bad["maxSellAmount"] = json!((consumed_in - 1).to_string());
                assert_ne!(call(&api, path, bad).await.0, StatusCode::OK);
            }
            if step["passed"] == true {
                full += 1;
            }
        }
        assert_eq!(full, expected, "{file}");
        if file == "meteora-orders-exact-out.json" {
            assert_eq!(fallback_success, 15, "{file} fallback count");
            assert_eq!(still_rejected, 16, "{file} rejected count");
        }
    }
}

#[tokio::test]
async fn orders_exact_out_rehashed_composed_plans_and_stale_views_are_rejected() {
    let f: Value = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/meteora-orders-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let (api, s) = setup(&f, 87);
    let p = &s.pools[0];
    let req = json!({"chainKey":p.chain_key,"kind":"EXACT_OUT","sellToken":p.token0,"buyToken":p.token1,"buyAmount":"1000","maxSellAmount":"1000000000000000","caller":"9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso","recipient":"HBjwLMmNpKkXR2w2qoyG6TUXeFC4r6DREQs1n3bYLj3S","slippageBps":50,"verification":"FAST"});
    let (status, q) = call(&api, "/v1/quote-exact-out", req.clone()).await;
    assert_eq!(status, StatusCode::OK, "{q}");
    let (_, evidence) = call(
        &api,
        &format!(
            "/internal/quotes/{}/evidence",
            q["quoteId"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    let original: xone_execution_plan::exact_out::ExactOutPlan =
        serde_json::from_value(evidence["execution_plan"].clone()).unwrap();
    for mode in 0..4 {
        let mut p = original.clone();
        let route = &mut p.allocation.routes[0];
        match mode {
            0 => route.factory = p.context.caller.clone(),
            1 => {
                let intermediate = p.context.caller.clone();
                let mut second = route.edges[0].clone();
                second.pool_id = p.context.recipient.clone();
                route.edges[0].to = intermediate.clone();
                route.edges.push(second);
                route.tokens.insert(1, intermediate);
                route.amounts.insert(1, "3".parse().unwrap());
            }
            2 => route.edges[0].protocol = xone_domain::v2_swap::PROFILE.into(),
            _ => p.context.recipient = route.edges[0].pool_id.clone(),
        }
        p.plan_hash = hash(&json!({"engine":p.engine,"context":p.context,"snapshot":p.snapshot,"allocation":p.allocation,"min_buy_amount":p.min_buy_amount,"max_sell_amount":p.max_sell_amount,"economic_policy_hash":p.economic_policy_hash})).unwrap();
        assert!(xone_execution_plan::exact_out::verify(&p).is_err());
    }
    api.replica.suspend("solana:mainnet-beta");
    assert_ne!(
        call(&api, "/v1/quote-exact-out", req).await.0,
        StatusCode::OK
    );
    assert_ne!(
        call(
            &api,
            &format!("/v1/quotes/{}/simulate", q["quoteId"].as_str().unwrap()),
            json!({})
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn quote_options_exposes_current_chain_pool_tokens_and_protocols() {
    let f: Value = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/meteora-orders-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let (api, snapshot) = setup(&f, 87);
    let (status, options) = call(&api, "/v1/quote-options", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{options}");
    let chain = options["chains"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["chainKey"] == snapshot.reference.block.chain_key)
        .unwrap();
    assert_eq!(chain["ready"], true);
    assert!(chain["viewId"].as_str().is_some());
    assert!(chain["graphVersion"].as_u64().is_some());
    assert_eq!(chain["poolCount"], 1);
    assert!(chain["protocols"]
        .as_array()
        .unwrap()
        .iter()
        .any(|protocol| protocol == &snapshot.pools[0].protocol));
    assert!(chain["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .any(|token| token.as_str() == Some(snapshot.pools[0].token0.as_str())));
    let pool = chain["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pool| pool["protocol"] == snapshot.pools[0].protocol)
        .unwrap();
    assert!(pool["quoteModes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|mode| mode == "EXACT_IN"));
    assert!(pool["quoteModes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|mode| mode == "EXACT_OUT"));
    assert_eq!(pool["execution"]["quote"], true);
    assert_eq!(pool["execution"]["unsignedPlan"], false);
}
