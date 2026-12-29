use axum::{body::{to_bytes, Body}, http::{Request, StatusCode}};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, Amount, Pool, Snapshot};
use xone_quote_api::Api;

fn setup() -> (Api, Snapshot) {
    let mut cfg = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    ).unwrap();
    cfg.token = "curve-exact-out-surplus-acceptance".into();
    cfg.config.routing.max_state_age_ms = 315_360_000_000;
    cfg.config.routing.max_hops = 1;
    cfg.config.routing.max_splits = 1;
    cfg.config.routing.split_parts = 2;
    cfg.config.routing.max_candidates = 8;
    cfg.config.api.quote_timeout_ms = 30_000;
    let api = Api::new(cfg).unwrap();
    let snapshot: Snapshot = serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    (api, snapshot)
}

fn pool() -> Pool {
    let fixture: Value = serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let mut raw = fixture["cases"].as_array().unwrap().iter()
        .find(|case| case["pool"]["protocol"] == "curve-plain2-basic")
        .unwrap()["pool"].clone();
    raw["pool_id"] = "0x0000000000000000000000000000000000000b01".into();
    raw["token0"] = "0x00000000000000000000000000000000000000b1".into();
    raw["token1"] = "0x00000000000000000000000000000000000000b2".into();
    raw["reserve0"] = "1000000000000".into();
    raw["reserve1"] = "1000000000000000000000000".into();
    raw["stable"]["rate0"] = "1000000000000000000000000000000".into();
    raw["stable"]["rate1"] = "1000000000000000000".into();
    serde_json::from_value(raw).unwrap()
}

fn install(api: &Api, snapshot: &mut Snapshot, pool: Pool) {
    snapshot.reference.online_generation += 1;
    snapshot.reference.journal_seq += 1;
    snapshot.reference.scope_hash = scope_hash(std::slice::from_ref(&pool)).unwrap();
    snapshot.reference.adapter_set_hash = hash(&BTreeSet::from([pool.adapter_version.clone()])).unwrap();
    snapshot.pools = vec![pool];
    api.replica.install_baseline(snapshot.clone()).unwrap();
}

async fn call(api: &Api, uri: &str, body: Value) -> (StatusCode, Value) {
    let method = if uri.starts_with("/internal/") { "GET" } else { "POST" };
    let response = api.handler().oneshot(
        Request::builder().method(method).uri(uri)
            .header("authorization", format!("Bearer {}", api.config.token))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string())).unwrap()
    ).await.unwrap();
    let status = response.status();
    let value = serde_json::from_slice(&to_bytes(response.into_body(), 8 << 20).await.unwrap()).unwrap();
    (status, value)
}

#[tokio::test]
async fn curve_low_to_high_exact_out_reports_target_actual_surplus_and_valid_plan() {
    let (api, mut snapshot) = setup();
    let pool = pool();
    let input: Amount = "1000000".parse().unwrap();
    let actual = xone_protocol_math::quote_exact_in(&pool, &input, true).unwrap().amount_out;
    let target = Amount(&actual.0 - 1u8);
    install(&api, &mut snapshot, pool.clone());
    let request = json!({
        "chainKey":"evm:31337", "kind":"EXACT_OUT", "sellToken":pool.token0,
        "buyToken":pool.token1, "buyAmount":target, "maxSellAmount":"1000000000000000000000000000",
        "caller":"0x00000000000000000000000000000000000000c1",
        "recipient":"0x00000000000000000000000000000000000000c2", "slippageBps":0,
        "verification":"FAST", "constraints":{"maxHops":1}
    });
    let (status, quote) = call(&api, "/v1/quote-exact-out", request).await;
    assert_eq!(status, StatusCode::OK, "{quote}");
    assert_eq!(quote["buyAmount"], json!(target));
    assert_eq!(quote["minBuyAmount"], json!(target));
    let gross: Amount = serde_json::from_value(quote["grossBuyAmount"].clone()).unwrap();
    assert!(gross > target);
    let surplus: Amount = serde_json::from_value(quote["outputSurplus"].clone()).unwrap();
    assert_eq!(surplus, Amount(&gross.0 - &target.0));
    assert_eq!(quote["intermediateSurplus"], json!({}));
    assert_eq!(quote["routes"][0]["target_output"], json!(target));
    assert_eq!(quote["routeSettlements"][0]["targetOutput"], json!(target));
    assert_eq!(
        quote["quality"]["costRanking"]["objective"],
        json!("MINIMUM_REQUIRED_SELL_AMOUNT")
    );
    assert_eq!(quote["quality"]["costRanking"]["costAdjustmentApplied"], json!(false));
    assert_eq!(quote["costs"]["deductedFromQuoteOutput"], json!(false));
    let id = quote["quoteId"].as_str().unwrap();
    let (status, evidence) = call(&api, &format!("/internal/quotes/{id}/evidence"), Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{evidence}");
    let plan: xone_execution_plan::exact_out::ExactOutPlan = serde_json::from_value(evidence["execution_plan"].clone()).unwrap();
    xone_execution_plan::exact_out::verify(&plan).unwrap();
    assert_eq!(plan.allocation.target_output, target);

    // Crypto2 can quote a minimum target with a surplus, but has no execution
    // template. Keep the historical plan rejection explicit at the API layer.
    let mut crypto2 = plan.clone();
    crypto2.allocation.routes[0].edges[0].protocol = "curve-crypto2-full".into();
    crypto2.allocation.routes[0].target_output = Some(target.clone());
    let err = xone_execution_plan::exact_out::verify(&crypto2).unwrap_err();
    assert_eq!(err.0, "EXACT_OUT_INVALID_PLAN");
}

#[tokio::test]
async fn curve_unreachable_exact_out_remains_an_error() {
    let (api, mut snapshot) = setup();
    let pool = pool();
    install(&api, &mut snapshot, pool.clone());
    let request = json!({
        "chainKey":"evm:31337", "kind":"EXACT_OUT", "sellToken":pool.token0,
        "buyToken":pool.token1, "buyAmount":"1000000000000000000000001", "maxSellAmount":"1000000000000000000000000000",
        "caller":"0x00000000000000000000000000000000000000c1",
        "recipient":"0x00000000000000000000000000000000000000c2", "slippageBps":0,
        "verification":"FAST", "constraints":{"maxHops":1}
    });
    let (status, body) = call(&api, "/v1/quote-exact-out", request.clone()).await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], json!("NO_ROUTE"));
}
