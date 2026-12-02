use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{hash, lfj, scope_hash, Amount, Pool, Snapshot};
use xone_quote_api::Api;
fn data() -> Value {
    serde_json::from_str(include_str!("../../../test/contracts/lfj-exact-out.json")).unwrap()
}
fn setup(f: &Value, index: usize) -> (Api, Snapshot) {
    let p: Pool = serde_json::from_value(f["cases"][index]["pool"].clone()).unwrap();
    setup_pools(p, None)
}
fn setup_pools(p: Pool, other: Option<Pool>) -> (Api, Snapshot) {
    let mut c = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    c.token = "lfj-exact-output-http-regression-credential".into();
    c.config.routing.max_state_age_ms = 315_360_000_000;
    c.config.api.quote_timeout_ms = 10000;
    c.config.routing.max_hops = 3;
    c.config.routing.max_splits = 1;
    c.config.routing.split_parts = 4;
    c.config.chains[0].key.clone_from(&p.chain_key);
    let api = Api::new(c).unwrap();
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let ledger = &p.lfj.as_ref().unwrap();
    s.reference.block.chain_key.clone_from(&p.chain_key);
    s.reference.block.number_or_slot = ledger.block_number;
    s.reference.block.hash = ledger.block_hash.clone();
    s.reference.block.timestamp_ms = ledger.timestamp * 1000;
    s.pools = vec![p];
    s.pools.extend(other);
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    s.reference.adapter_set_hash = hash(
        &s.pools
            .iter()
            .map(|p| &p.adapter_version)
            .collect::<std::collections::BTreeSet<_>>(),
    )
    .unwrap();
    api.replica.install_baseline(s.clone()).unwrap();
    (api, s)
}
fn req(f: &Value, p: &Pool, zero: bool, target: &str) -> Value {
    let (sell, buy) = if zero {
        (&p.token0, &p.token1)
    } else {
        (&p.token1, &p.token0)
    };
    json!({"chainKey":"evm:31337","kind":"EXACT_OUT","sellToken":sell,"buyToken":buy,"buyAmount":target,"maxSellAmount":"1000000000000000000000000","caller":f["deployment"]["sender"],"recipient":"0x000000000000000000000000000000000000beef","slippageBps":50,"verification":"FAST","constraints":{"maxHops":3}})
}
async fn call(api: &Api, url: &str, body: Value) -> (StatusCode, Value) {
    let response = api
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
    let status = response.status();
    let value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap();
    (status, value)
}
#[tokio::test]
async fn lfj_http_options_only_offer_directions_with_reachable_liquidity() {
    let f = data();
    let mut lfj: Pool = serde_json::from_value(f["cases"][0]["pool"].clone()).unwrap();
    let mut v3: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    lfj.chain_key = "evm:43114".into();
    v3.chain_key = lfj.chain_key.clone();
    let active = lfj::field(&lfj.lfj.as_ref().unwrap().parameters, 232, 24) as u32;
    for have_liquidity in [false, true] {
        let state = lfj.lfj.as_mut().unwrap();
        state.bins.clear();
        state.raw_reserve0 = state.protocol_fees0.clone();
        state.raw_reserve1 = state.protocol_fees1.clone();
        if have_liquidity {
            state.raw_reserve1.0 += 100u8;
            state.bins.push(lfj::LfjBin {
                id: active,
                reserve0: Amount::zero(),
                reserve1: "100".parse().unwrap(),
                total_shares: "100".parse().unwrap(),
            });
        }
        let (api, _) = setup_pools(lfj.clone(), Some(v3.clone()));
        let (status, options) = call(&api, "/v1/quote-options", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let pools = options["chains"][0]["pools"].as_array().unwrap();
        let pool = pools.iter().find(|p| p["poolId"] == lfj.pool_id).unwrap();
        assert_eq!(pool["available"], have_liquidity);
        if have_liquidity {
            assert_eq!(
                pool["directions"],
                json!([{"sellToken":lfj.token0,"buyToken":lfj.token1,"quoteModes":["EXACT_IN","EXACT_OUT"]}])
            );
        } else {
            assert_eq!(pool["unavailableReason"], "LFJ_NO_REACHABLE_LIQUIDITY");
            assert_eq!(pool["directions"], json!([]));
            let mut request = req(&f, &v3, true, "5");
            request["chainKey"] = json!(v3.chain_key);
            let fields = request.as_object_mut().unwrap();
            fields.remove("caller");
            fields.remove("recipient");
            let (status, quote) = call(&api, "/v1/quote-exact-out", request).await;
            assert_eq!(status, StatusCode::OK, "{quote}");
            assert_eq!(
                quote["quality"]["excludedPools"][&lfj.pool_id],
                "LFJ_NO_REACHABLE_LIQUIDITY"
            );
            assert_eq!(quote["quality"]["candidatePoolIds"], json!([v3.pool_id]));
        }
    }
}
#[tokio::test]
async fn avalanche_lfj_v3_http_estimates_two_hops_without_wallets() {
    let f = data();
    let sample = f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["original"]["active_offset"] == 500 && c["zero_for_one"] == true)
        .unwrap();
    let mut lfj: Pool = serde_json::from_value(sample["pool"].clone()).unwrap();
    let mut v3: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    lfj.chain_key = "evm:43114".into();
    v3.chain_key = lfj.chain_key.clone();
    v3.token1 = lfj.token1.clone();
    let (api, snapshot) = setup_pools(lfj.clone(), Some(v3.clone()));

    for (first, last, target) in [(&lfj, &v3, "5"), (&v3, &lfj, "7")] {
        let mut request = json!({
            "chainKey": "evm:43114",
            "kind": "EXACT_OUT",
            "sellToken": first.token0,
            "buyToken": last.token0,
            "buyAmount": target,
            "maxSellAmount": "1000",
            "slippageBps": 50,
            "verification": "FAST",
            "constraints": {"maxHops": 2}
        });
        let (code, quote) = call(&api, "/v1/quote-exact-out", request.clone()).await;
        assert_eq!(code, StatusCode::OK, "{quote}");
        let route = &quote["routes"][0];
        assert_eq!(quote["estimateOnly"], true);
        assert_eq!(
            quote["snapshotRef"]["block"]["hash"],
            snapshot.reference.block.hash
        );
        assert_eq!(quote["buyAmount"], target);
        assert_eq!(route["edges"][0]["pool_id"], first.pool_id);
        assert_eq!(route["edges"][1]["pool_id"], last.pool_id);
        if first.lfj.is_some() {
            // The original Pair delivers 8 for the 7-unit intermediate target.
            assert_eq!(route["amounts"][1], "7");
            assert_eq!(route["intermediate_surplus"][&first.token1], "1");
            assert_eq!(quote["outputSurplus"], "0");
        } else {
            assert!(route.get("intermediate_surplus").is_none());
        }
        request["constraints"]["maxHops"] = json!(1);
        let (_, one_hop) = call(&api, "/v1/quote-exact-out", request).await;
        assert_eq!(one_hop["error"], "NO_ROUTE");
    }
}
#[tokio::test]
async fn lfj_http_reports_original_minimum_input_actual_output_and_surplus() {
    let f = data();
    let mut count = 0;
    let mut extra = 0;
    for (index, c) in f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .filter(|(_, c)| c["full_target"] == true)
    {
        let (api, s) = setup(&f, index);
        let request = req(
            &f,
            &s.pools[0],
            c["zero_for_one"].as_bool().unwrap(),
            c["target_output"].as_str().unwrap(),
        );
        let (code, q) = call(&api, "/v1/quote-exact-out", request.clone()).await;
        assert_eq!(code, StatusCode::OK, "case {index}: {q}");
        assert_eq!(q["requiredSellAmount"], c["required_input"]);
        assert_eq!(q["grossBuyAmount"], c["actual_output"]);
        assert_eq!(q["minBuyAmount"], request["buyAmount"]);
        assert_eq!(q["outputSurplus"], c["output_surplus"]);
        let bound = &q["quality"]["objectiveBound"];
        assert_eq!(
            bound["scope"],
            "RETAINED_SUPPORTED_PATHS_INCLUDING_LFJ_AT_SNAPSHOT"
        );
        assert_eq!(bound["objective"], "REQUIRED_INPUT_LOWER_BOUND");
        assert_eq!(bound["candidatePaths"], 1);
        let lower: Amount = serde_json::from_value(bound["limitAtoms"].clone()).unwrap();
        let required: Amount = serde_json::from_value(c["required_input"].clone()).unwrap();
        assert!(lower <= required);
        assert_eq!(bound["gapAtoms"], (&required.0 - &lower.0).to_string());
        let pool = s.pools[0].lfj.as_ref().unwrap();
        if lfj::field(&pool.parameters, 232, 24) == 1 << 23 {
            // Both directions have output liquidity at the unit-price bin.
            assert_eq!(bound["limitAtoms"], request["buyAmount"]);
            let (code, estimate) = call(
                &api,
                "/v1/quote",
                json!({
                    "chainKey": request["chainKey"], "kind": "EXACT_IN",
                    "sellToken": request["sellToken"], "buyToken": request["buyToken"],
                    "sellAmount": c["required_input"], "slippageBps": 50,
                    "verification": "FAST", "constraints": request["constraints"],
                }),
            )
            .await;
            assert_eq!(code, StatusCode::OK, "case {index}: {estimate}");
            assert_eq!(estimate["estimateOnly"], true);
            assert_eq!(estimate["grossBuyAmount"], c["actual_output"]);
            let output: Amount = serde_json::from_value(c["actual_output"].clone()).unwrap();
            assert_eq!(
                estimate["quality"]["objectiveBound"],
                json!({
                    "scope": "RETAINED_SUPPORTED_PATHS_INCLUDING_LFJ_AT_SNAPSHOT",
                    "objective": "GROSS_OUTPUT_UPPER_BOUND",
                    "candidatePaths": 1,
                    "limitAtoms": c["required_input"],
                    "gapAtoms": (&required.0 - &output.0).to_string(),
                })
            );
        }
        assert_eq!(q["refund"], "0");
        assert_eq!(q["verification"]["level"], "INDICATIVE");
        assert!(q["netSellAmountEstimate"].is_null());
        let (_, e) = call(
            &api,
            &format!(
                "/internal/quotes/{}/evidence",
                q["quoteId"].as_str().unwrap()
            ),
            Value::Null,
        )
        .await;
        let p: xone_execution_plan::exact_out::ExactOutPlan =
            serde_json::from_value(e["execution_plan"].clone()).unwrap();
        xone_execution_plan::exact_out::verify(&p).unwrap();
        assert_eq!(
            p.allocation.gross_output().to_string(),
            c["actual_output"].as_str().unwrap()
        );
        assert_eq!(
            p.allocation.routes[0].output_target().to_string(),
            c["target_output"].as_str().unwrap()
        );
        let proposals = p
            .allocation
            .routes
            .iter()
            .map(|r| xone_optimizer::exact_out::ExactOutProposal {
                edges: r.edges.clone(),
                amount_out: r.output_target().clone(),
            })
            .collect::<Vec<_>>();
        let recomputed = xone_optimizer::exact_out::evaluate_allocation(
            &s.pools,
            &proposals,
            &p.allocation.target_output,
            &p.allocation.input_budget,
            xone_routing::Funds {
                sender: request["caller"].as_str().unwrap(),
                recipient: request["recipient"].as_str().unwrap(),
            },
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(recomputed).unwrap(),
            serde_json::to_value(&p.allocation).unwrap()
        );
        if c["output_surplus"] != "0" {
            assert!(p.allocation.gross_buy_amount.is_some());
            assert!(p.allocation.routes[0].target_output.is_some());
            extra += 1;
        } else {
            assert!(p.allocation.gross_buy_amount.is_none());
            assert!(p.allocation.routes[0].target_output.is_none());
            assert!(e["execution_plan"]["allocation"]
                .get("gross_buy_amount")
                .is_none());
        }
        count += 1;
    }
    assert_eq!((count, extra), (216, 60));
}
#[tokio::test]
async fn lfj_http_rejects_partial_targets_short_budget_internal_funds_and_false_execution() {
    let f = data();
    let (api, mut s) = setup(&f, 0);
    let request = req(&f, &s.pools[0], true, "10000");
    let (code, q) = call(&api, "/v1/quote-exact-out", request.clone()).await;
    assert_eq!(code, StatusCode::OK, "{q}");
    let required: xone_domain::Amount = q["requiredSellAmount"].as_str().unwrap().parse().unwrap();
    let mut short = request.clone();
    short["maxSellAmount"] = (required.0 - 1u8).to_string().into();
    assert_eq!(
        call(&api, "/v1/quote-exact-out", short).await.1["error"],
        "EXACT_OUT_MAX_INPUT"
    );
    let mut partial = request.clone();
    partial["buyAmount"] = "100000000".into();
    assert_eq!(
        call(&api, "/v1/quote-exact-out", partial).await.1["error"],
        "NO_ROUTE"
    );
    for address in [
        &s.pools[0].pool_id,
        &s.pools[0].lfj.as_ref().unwrap().factory,
        &s.pools[0].lfj.as_ref().unwrap().implementation,
    ] {
        let mut bad = request.clone();
        bad["recipient"] = address.clone().into();
        assert_eq!(
            call(&api, "/v1/quote-exact-out", bad).await.1["error"],
            "EXACT_OUT_UNMODELED_SELF_FUNDING"
        );
    }
    for (op, error) in [
        ("build", "EXECUTION_ADAPTER_UNSUPPORTED"),
        ("simulate", "INDEPENDENT_SIMULATION_UNAVAILABLE"),
    ] {
        assert_eq!(
            call(
                &api,
                &format!("/v1/quotes/{}/{op}", q["quoteId"].as_str().unwrap()),
                json!({})
            )
            .await
            .1["error"],
            error
        );
    }
    let mut verified = request;
    verified["verification"] = "VERIFIED".into();
    assert_eq!(
        call(&api, "/v1/quote-exact-out", verified).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    s.reference.canonical_epoch += 1;
    s.reference.online_generation += 1;
    s.reference.journal_seq += 1;
    api.replica.install_baseline(s).unwrap();
    assert_eq!(
        call(
            &api,
            &format!("/v1/quotes/{}/build", q["quoteId"].as_str().unwrap()),
            json!({})
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
}
#[tokio::test]
async fn lfj_rehashed_plan_cannot_hide_surplus_or_move_it_to_an_unmodeled_template() {
    let f = data();
    let (index, c) = f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .find(|(_, c)| c["full_target"] == true && c["output_surplus"] != "0")
        .unwrap();
    let (api, s) = setup(&f, index);
    let request = req(
        &f,
        &s.pools[0],
        c["zero_for_one"].as_bool().unwrap(),
        c["target_output"].as_str().unwrap(),
    );
    let (code, q) = call(&api, "/v1/quote-exact-out", request).await;
    assert_eq!(code, StatusCode::OK);
    let (_, e) = call(
        &api,
        &format!(
            "/internal/quotes/{}/evidence",
            q["quoteId"].as_str().unwrap()
        ),
        Value::Null,
    )
    .await;
    let p: xone_execution_plan::exact_out::ExactOutPlan =
        serde_json::from_value(e["execution_plan"].clone()).unwrap();
    for mode in 0..4 {
        let mut a = p.allocation.clone();
        match mode {
            0 => a.gross_buy_amount = None,
            1 => a.routes[0].target_output = None,
            2 => a.routes[0].target_output = Some(a.routes[0].amount_out.clone()),
            _ => a.routes[0].edges[0].protocol = xone_domain::v2_swap::PROFILE.into(),
        };
        assert!(
            xone_execution_plan::exact_out::build(
                &p.context,
                &a,
                &p.snapshot,
                &p.economic_policy_hash
            )
            .is_err(),
            "mode {mode}"
        );
    }
}
