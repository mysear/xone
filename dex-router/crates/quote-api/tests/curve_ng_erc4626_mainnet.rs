use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use prost::Message;
use serde::Deserialize;
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_domain::{wire::OnlineSnapshot, wire_conversion::snapshot_from_proto, Amount};
use xone_quote_api::Api;

#[derive(Deserialize)]
struct Evidence {
    protobuf_hex: String,
    quotes: Vec<Quote>,
}

#[derive(Deserialize)]
struct Quote {
    sell: String,
    buy: String,
    amount_in: Amount,
    amount_out: Amount,
}

#[tokio::test]
async fn go_mainnet_curve_ng_erc4626_snapshot_quotes_both_directions() {
    let evidence: Evidence =
        serde_json::from_str(include_str!("fixtures/curve_ng_erc4626_mainnet.json")).unwrap();
    let wire = hex::decode(evidence.protobuf_hex).unwrap();
    let snapshot = snapshot_from_proto(OnlineSnapshot::decode(wire.as_slice()).unwrap()).unwrap();
    assert_eq!(snapshot.reference.block.number_or_slot, 26_520_230);
    assert_eq!(
        snapshot.reference.block.hash,
        "0x90baaf64801df21ddbd23ac8181dea6efc92824b9430e200438d15b5e463f28c"
    );
    let mut config = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    config.token = "curve-ng-erc4626-mainnet-test".into();
    config
        .config
        .chains
        .iter_mut()
        .find(|chain| chain.key == "evm:31337")
        .unwrap()
        .key = "evm:1".into();
    config.config.routing.max_state_age_ms = 315_360_000_000;
    config.config.routing.max_hops = 1;
    config.config.routing.max_splits = 1;
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    assert_eq!(evidence.quotes.len(), 8);
    for quote in evidence.quotes {
        let request = json!({
            "chainKey": "evm:1", "kind": "EXACT_IN", "sellToken": quote.sell,
            "buyToken": quote.buy, "sellAmount": quote.amount_in,
            "slippageBps": 0, "verification": "FAST", "constraints": {"maxHops": 1}
        });
        let response = api
            .handler()
            .oneshot(
                Request::post("/v1/quote")
                    .header("authorization", format!("Bearer {}", api.config.token))
                    .header("content-type", "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 8 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        if quote.amount_out == Amount::zero() {
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(body["error"], "NO_ROUTE");
        } else {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["estimateOnly"], true);
            assert_eq!(body["grossBuyAmount"], json!(quote.amount_out));
        }
    }
}
