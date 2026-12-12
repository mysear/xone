use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, Amount, Pool, Snapshot};
use xone_quote_api::Api;
async fn call(api: &Api, path: &str, value: Value) -> (StatusCode, Value) {
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .method(if path == "/v1/quote-options" {
                    "GET"
                } else {
                    "POST"
                })
                .uri(path)
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::from(value.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (
        response.status(),
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap(),
    )
}
#[tokio::test]
async fn raydium_output_target_http_plan_and_protocol_view_match_original() {
    let f: Value = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/raydium-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let inputs: Value =
        serde_json::from_str(include_str!("../../../test/contracts/raydium-quotes.json")).unwrap();
    assert_eq!(inputs["reference"]["revision"], f["reference"]["revision"]);
    let outputs = f["cases"].as_array().unwrap();
    let small = outputs
        .iter()
        .filter(|c| c["expected"]["reverted"] != true && c["target"] == "1000")
        .take(24)
        .map(|c| (c, None));
    // Pair original native helpers by the complete pre-swap state. Large trades
    // make finite-reserve price impact visible even after atomic rounding.
    let paired = inputs["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| {
            c["input"] == "9007199254740993"
                && c["pool"]["reserve0"] == "1000000000000"
                && c["pool"]["fee_numerator"] == 2500
                && c["pool"]["raydium_cpmm"]["creator_fee_rate"] == 500
        })
        .map(|input| {
            let side = if input["zero_for_one"] == true {
                "reserve1"
            } else {
                "reserve0"
            };
            let half = (input["pool"][side]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                / 2)
            .to_string();
            let output = outputs
                .iter()
                .find(|c| {
                    c["target"] == half
                        && c["zero_for_one"] == input["zero_for_one"]
                        && c["pool"] == input["pool"]
                })
                .unwrap();
            (output, Some(input))
        });
    let mut modes = BTreeSet::new();
    let mut count = 0;
    for (c, original_input) in small.chain(paired) {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let mut config = xone_config::load(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
            "dex-router",
        )
        .unwrap();
        config.config.chains[1].key = p.chain_key.clone();
        config.config.routing.max_splits = 1;
        config.config.routing.max_state_age_ms = 315_360_000_000;
        config.config.api.requests_per_minute = 10000;
        let api = Api::new(config).unwrap();
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let state = p.raydium_cpmm.as_ref().unwrap();
        snapshot.reference.block.chain_key = p.chain_key.clone();
        snapshot.reference.block.number_or_slot = state.bank_slot;
        snapshot.reference.block.timestamp_ms = state.bank_unix_timestamp * 1000;
        snapshot.reference.block.hash = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d".into();
        snapshot.reference.block.parent_hash =
            "6JdEP7ezaY73fdFvpsTFhtPnvNEBe2UP6r47gMajzs2n".into();
        snapshot.reference.owner_service = "chain-parser-rust".into();
        snapshot.pools = vec![p.clone()];
        snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
        snapshot.reference.adapter_set_hash = hash(&vec![p.adapter_version.clone()]).unwrap();
        snapshot.source = "CONTROLLED_ORIGINAL_NATIVE_HELPER_NOT_SBF".into();
        api.replica.install_baseline(snapshot).unwrap();
        let zero = c["zero_for_one"].as_bool().unwrap();
        let request = json!({"chainKey":p.chain_key,"kind":"EXACT_OUT","sellToken":if zero{&p.token0}else{&p.token1},"buyToken":if zero{&p.token1}else{&p.token0},"buyAmount":c["target"],"maxSellAmount":u64::MAX.to_string(),"caller":"9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso","recipient":"4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE","slippageBps":50,"verification":"FAST"});
        let (status, q) = call(&api, "/v1/quote-exact-out", request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{q}");
        assert_eq!(q["requiredSellAmount"], c["expected"]["amount_in"]);
        assert_eq!(q["grossBuyAmount"], c["target"]);
        assert_eq!(q["outputSurplus"], "0");
        assert_eq!(q["verification"]["level"], "INDICATIVE");
        let (reserve_in, reserve_out) = if zero {
            (&p.reserve0, &p.reserve1)
        } else {
            (&p.reserve1, &p.reserve0)
        };
        // Relax integer rounding only. Creator fees apply to the selected
        // token, while protocol and fund fees are shares of the trade fee.
        let creator = if state.creator_fee_enabled {
            state.creator_fee_rate
        } else {
            0
        };
        let on_input =
            state.creator_fee_on == 0 || state.creator_fee_on == if zero { 1 } else { 2 };
        let scale = p.fee_denominator;
        let entering = scale - p.fee_numerator - if on_input { creator } else { 0 };
        let leaving = scale - if on_input { 0 } else { creator };
        let target: Amount = serde_json::from_value(c["target"].clone()).unwrap();
        let remaining = &reserve_out.0 * leaving - &target.0 * scale;
        let denominator = remaining * entering;
        let numerator = &reserve_in.0 * &target.0 * scale * scale;
        let lower = (numerator + &denominator - 1u8) / denominator;
        let required: Amount = serde_json::from_value(q["requiredSellAmount"].clone()).unwrap();
        assert!(lower <= required.0);
        let bound = &q["quality"]["objectiveBound"];
        assert_eq!(
            bound["scope"],
            "RETAINED_SUPPORTED_PATHS_INCLUDING_RAYDIUM_CPMM_AT_SNAPSHOT"
        );
        assert_eq!(bound["objective"], "REQUIRED_INPUT_LOWER_BOUND");
        assert_eq!(bound["candidatePaths"], 1);
        assert_eq!(bound["limitAtoms"], lower.to_string());
        assert_eq!(bound["gapAtoms"], (&required.0 - lower).to_string());
        let sell = original_input.map_or(&q["requiredSellAmount"], |input| &input["input"]);
        let (status, estimate) = call(&api, "/v1/quote", json!({
            "chainKey": request["chainKey"], "kind": "EXACT_IN", "sellToken": request["sellToken"],
            "buyToken": request["buyToken"], "sellAmount": sell,
            "slippageBps": 0, "verification": "FAST"
        })).await;
        assert_eq!(status, StatusCode::OK, "{estimate}");
        assert_eq!(estimate["snapshotRef"], q["snapshotRef"]);
        if let Some(input) = original_input {
            assert_eq!(estimate["grossBuyAmount"], input["expected"]["amount_out"]);
            modes.insert((zero, state.creator_fee_enabled, state.creator_fee_on));
        }
        let input: Amount = serde_json::from_value(sell.clone()).unwrap();
        let effective = &input.0 * entering;
        let upper =
            &reserve_out.0 * leaving * &effective / ((&reserve_in.0 * scale + effective) * scale);
        let output: Amount = serde_json::from_value(estimate["grossBuyAmount"].clone()).unwrap();
        assert!(upper >= output.0);
        let bound = &estimate["quality"]["objectiveBound"];
        assert_eq!(bound["scope"], q["quality"]["objectiveBound"]["scope"]);
        assert_eq!(bound["candidatePaths"], 1);
        assert_eq!(bound["objective"], "GROSS_OUTPUT_UPPER_BOUND");
        assert_eq!(bound["limitAtoms"], upper.to_string());
        assert_eq!(bound["gapAtoms"], (upper - output.0).to_string());
        let (status, options) = call(&api, "/v1/quote-options", Value::Null).await;
        assert_eq!(status, StatusCode::OK);
        let chain = options["chains"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["chainKey"] == p.chain_key)
            .unwrap();
        assert_eq!(
            chain["protocolViews"][0]["capabilities"]["quoteModes"],
            json!(["EXACT_IN", "EXACT_OUT"])
        );
        assert_eq!(chain["protocolViews"][0]["ready"], true);
        assert_eq!(
            chain["pools"][0]["protocolViewId"],
            chain["protocolViews"][0]["viewId"]
        );
        assert_eq!(chain["pools"][0]["execution"]["preparation"], false);
        let mut low = request;
        low["maxSellAmount"] = (c["expected"]["amount_in"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            - 1)
        .to_string()
        .into();
        let (status, _) = call(&api, "/v1/quote-exact-out", low).await;
        assert_ne!(status, StatusCode::OK);
        count += 1;
    }
    assert_eq!(count, 36);
    assert_eq!(modes.len(), 2 * 2 * 3);
}
