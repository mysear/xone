//! Public HTTP regression against a small independent integer allocation oracle.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::Snapshot;
use xone_quote_api::Api;

fn instance(cost: &str, max_splits: usize, evaluations: usize) -> Api {
    let mut cfg = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    cfg.token = "cost-fallback-http-regression-credential".into();
    cfg.config.routing.max_splits = max_splits;
    cfg.config.routing.split_parts = 6;
    cfg.config.routing.max_expansions = evaluations;
    cfg.config.routing.route_activation_cost = cost.parse().unwrap();
    cfg.config.api.quote_timeout_ms = 5000;
    let api = Api::new(cfg).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut pool = snapshot.pools.last().unwrap().clone();
    pool.reserve0 = "1000".parse().unwrap();
    pool.reserve1 = "1000".parse().unwrap();
    snapshot.pools = (0..3)
        .map(|i| {
            let mut p = pool.clone();
            p.pool_id = format!("fallback-ac-{i}");
            p
        })
        .collect();
    snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    api
}
async fn quote(api: &Api) -> Value {
    let req = json!({"chainKey":"evm:31337","kind":"EXACT_IN","sellToken":"A","buyToken":"C","sellAmount":"903","caller":"0x0000000000000000000000000000000000000001","recipient":"0x0000000000000000000000000000000000000002","slippageBps":50,"verification":"FAST"});
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/quote")
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::from(req.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::OK, "{value}");
    value
}
fn swap(input: u128) -> u128 {
    input * 997 * 1000 / (1000 * 1000 + input * 997)
}

fn oracle(parts: u128, cost: u128) -> (u128, usize) {
    let mut best = (0, 0, 0);
    for a in 0..=parts {
        for b in 0..=parts - a {
            let (mut used, mut gross, mut count) = (0u128, 0u128, 0usize);
            for units in [a, b, parts - a - b] {
                let input = 903 * (used + units) / parts - 903 * used / parts;
                used += units;
                if input > 0 {
                    gross += swap(input);
                    count += 1;
                }
            }
            let score = gross.saturating_sub(cost * count as u128);
            if (score, gross) > (best.0, best.1) {
                best = (score, gross, count);
            }
        }
    }
    (best.1, best.2)
}
fn replay(q: &Value) {
    let mut pools =
        std::collections::BTreeSet::from(["fallback-ac-0", "fallback-ac-1", "fallback-ac-2"]);
    let (mut sold, mut received) = (0u128, 0u128);
    for route in q["routes"].as_array().unwrap() {
        let path = &route["path"];
        let edges = path["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 1);
        assert!(pools.remove(edges[0]["pool_id"].as_str().unwrap()));
        assert_eq!(edges[0]["zero_for_one"], true);
        assert_eq!(path["tokens"], json!(["A", "C"]));
        let input = route["amount_in"]
            .as_str()
            .unwrap()
            .parse::<u128>()
            .unwrap();
        assert!(input > 0 && input <= 903);
        let output = swap(input);
        assert_eq!(route["amount_in"], path["amount_in"]);
        assert_eq!(route["amount_out"], path["amount_out"]);
        assert_eq!(route["amount_out"], output.to_string());
        let (x, y) = (1000 + input, 1000 - output);
        let adjusted = x * 1000 - input * 3;
        assert!(adjusted * y >= 1_000_000_000);
        assert!(adjusted * (y - 1) < 1_000_000_000);
        sold += input;
        received += output;
    }
    assert_eq!(sold, 903);
    assert_eq!(q["grossBuyAmount"], received.to_string());
}
fn disclosure(q: &Value, cost: &str) {
    let costs = &q["costs"];
    let ranking = &q["quality"]["costRanking"];
    assert_eq!(costs["proposalActivationCostBuyToken"], "0");
    assert_eq!(costs["ignoredConfiguredActivationCostBuyToken"], cost);
    assert_eq!(costs["configuredActivationCostApplied"], false);
    assert_eq!(costs["chainFeeCompleteness"], "UNAVAILABLE");
    for field in [
        "gasUnits",
        "gasNative",
        "l1DataNative",
        "approvalNative",
        "totalNativeEstimate",
    ] {
        assert!(costs[field].is_null(), "{field}");
    }
    assert!(q["netBuyAmountEstimate"].is_null());
    assert_eq!(ranking["version"], "xone-cost-unavailable-ranking/1");
    assert_eq!(ranking["objective"], "MAXIMUM_GROSS_BUY_AMOUNT");
    assert_eq!(ranking["costAdjustmentApplied"], false);
    assert_eq!(q["verification"]["level"], "INDICATIVE");
}
#[tokio::test]
async fn unavailable_cost_exact_in_ignores_unvalued_penalty_and_beats_the_grid() {
    assert_eq!(oracle(6, 0), (690, 3));
    assert_eq!(oracle(6, 100), (620, 2));
    // One part per atom covers every integer allocation, including zero legs.
    let best = oracle(903, 0);
    assert_eq!(best, (692, 3));
    for cost in ["0", "100", "340282366920938463463374607431768211456"] {
        let q = quote(&instance(cost, 3, 1000)).await;
        replay(&q);
        assert_eq!(q["grossBuyAmount"], best.0.to_string());
        assert_eq!(q["routes"].as_array().unwrap().len(), best.1);
        assert_eq!(q["consumedIn"], "903");
        assert_eq!(q["refund"], "0");
        let search = &q["quality"]["allocationSearch"];
        assert_eq!(search["exhaustiveWithinGrid"], true);
        assert_eq!(search["selectedOutsideGrid"], true);
        assert!(search["offGridEvaluations"].as_u64().unwrap() > 0);
        disclosure(&q, cost);
    }
}
#[tokio::test]
async fn unavailable_cost_fallback_preserves_user_constraints_and_budget_exhaustion() {
    let q = quote(&instance("100", 1, 1000)).await;
    assert_eq!(q["routes"].as_array().unwrap().len(), 1);
    assert_eq!(q["grossBuyAmount"], "473");
    disclosure(&q, "100");
    let q = quote(&instance("100", 3, 20)).await;
    assert_eq!(q["quality"]["budgetExhausted"], true);
    assert_eq!(
        q["quality"]["allocationSearch"]["exhaustiveWithinGrid"],
        false
    );
    disclosure(&q, "100");
}
