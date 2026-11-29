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

#[derive(Deserialize)]
struct MinedExchange {
    parent_protobuf_hex: String,
    after_protobuf_hex: String,
    transaction_hash: String,
    amount_in: Amount,
    amount_out: Amount,
}

#[test]
fn go_mainnet_curve_ng_erc4626_mined_exchange_matches_full_post_state() {
    let evidence: MinedExchange =
        serde_json::from_str(include_str!("fixtures/curve_ng_erc4626_replay.json")).unwrap();
    assert_eq!(
        evidence.transaction_hash,
        "0xdaa19b8c4910dde5fcc0dee225a020b18659d67f1de0c9a589fd4f9c8bc35b20"
    );
    let [parent, after] = [evidence.parent_protobuf_hex, evidence.after_protobuf_hex].map(|wire| {
        let bytes = hex::decode(wire).unwrap();
        snapshot_from_proto(OnlineSnapshot::decode(bytes.as_slice()).unwrap()).unwrap()
    });
    assert_eq!(after.reference.block.number_or_slot, 26_519_703);
    assert_eq!(
        after.reference.block.parent_hash,
        parent.reference.block.hash
    );
    assert_eq!(
        after.reference.block.number_or_slot,
        parent.reference.block.number_or_slot + 1
    );

    let mut pool = parent.pools.into_iter().next().unwrap();
    let observed = &after.pools[0];
    let state = pool.multi_asset.as_mut().unwrap();
    let after_state = observed.multi_asset.as_ref().unwrap();
    let ng = state.curve_ng.as_mut().unwrap();
    let after_ng = after_state.curve_ng.as_ref().unwrap();
    assert_eq!(ng.erc4626_rates.len(), 1);
    assert_ne!(ng.erc4626_rates, after_ng.erc4626_rates);
    // Go matched the later snapshot's rate against the actual nested STATICCALL.
    ng.erc4626_rates.clone_from(&after_ng.erc4626_rates);
    ng.timestamp = after_ng.timestamp;
    ng.block_number = after_ng.block_number;
    ng.block_hash.clone_from(&after_ng.block_hash);
    state.assets[1]
        .scaling
        .clone_from(&after_state.assets[1].scaling);
    let outcome = xone_protocol_math::multi_asset::quote_exact_in_tokens(
        &pool,
        &evidence.amount_in,
        &pool.token0,
        &pool.token1,
    )
    .unwrap();
    assert_eq!(outcome.amount_out, evidence.amount_out);
    assert_eq!(outcome.next_pool, *observed);
}

#[tokio::test]
async fn go_mainnet_curve_ng_erc4626_snapshot_quotes_both_directions() {
    check_mainnet_quotes(
        include_str!("fixtures/curve_ng_erc4626_mainnet.json"),
        "0x167478921b907422f8e88b43c4af2b8bea278d3a",
        xone_domain::curve_ng_state::ERC4626_ADAPTER,
        0,
        2,
    )
    .await;
}

#[tokio::test]
async fn go_mainnet_curve_ng_oracle_snapshot_quotes_both_directions() {
    for (evidence, address, shares) in [
        (
            include_str!("fixtures/curve_ng_oracle_apyusd-apxusd.json"),
            "0xe41be7b340f7c2eda4da1e99b42ee1b228b526b7",
            0,
        ),
        (
            include_str!("fixtures/curve_ng_oracle_reusd-susde.json"),
            "0x5c2ab69eb2bf12a2f4572d178687bd4660512972",
            1,
        ),
    ] {
        check_mainnet_quotes(
            evidence,
            address,
            xone_domain::curve_ng_state::ORACLE_ADAPTER,
            1,
            shares,
        )
        .await;
    }
}

#[tokio::test]
async fn go_mainnet_curve_ng_rebasing_snapshot_quotes_both_directions() {
    check_mainnet_quotes(
        include_str!("fixtures/curve_ng_rebasing_link-stlink.json"),
        "0x7e13876b92f1a62c599c231f783f682e96b91761",
        xone_domain::curve_ng_state::REBASING_ADAPTER,
        0,
        0,
    )
    .await;
}

#[tokio::test]
async fn go_mainnet_curve_ng_rebasing_mined_exchanges_match_pool_state() {
    #[derive(Deserialize)]
    struct RebasingExchange {
        #[serde(flatten)]
        exchange: MinedExchange,
        sell_index: usize,
        requested_input: Amount,
    }

    for (raw, number, sell, rounding_loss, tx_hash) in [
        (
            include_str!("fixtures/curve_ng_rebasing_link-to-stlink.json"),
            26_520_118,
            0,
            0u8,
            "0x1b1fbfe6759760d81af0490be8185cffcb0ee49cf6f058a3cb2d22fb75133c53",
        ),
        (
            include_str!("fixtures/curve_ng_rebasing_stlink-to-link.json"),
            26_520_416,
            1,
            1u8,
            "0x1bce43262b88d1e1ed0b27e0cc6721f46d46ed6deac74ee0be3bbd3f40cd1494",
        ),
    ] {
        let evidence: RebasingExchange = serde_json::from_str(raw).unwrap();
        let trade = evidence.exchange;
        assert_eq!(trade.transaction_hash, tx_hash);
        assert_eq!(evidence.sell_index, sell);
        assert_eq!(
            evidence.requested_input.0,
            &trade.amount_in.0 + rounding_loss
        );
        let [parent, after] = [trade.parent_protobuf_hex, trade.after_protobuf_hex].map(|wire| {
            let bytes = hex::decode(wire).unwrap();
            snapshot_from_proto(OnlineSnapshot::decode(bytes.as_slice()).unwrap()).unwrap()
        });
        assert_eq!(after.reference.block.number_or_slot, number);
        assert_eq!(parent.reference.block.number_or_slot + 1, number);
        assert_eq!(
            parent.reference.block.hash,
            after.reference.block.parent_hash
        );
        let api = mainnet_api(parent.clone());
        let mut pool = parent.pools.into_iter().next().unwrap();
        let observed = &after.pools[0];
        assert_eq!(
            pool.adapter_version,
            xone_domain::curve_ng_state::STLINK_ADAPTER
        );
        let state = pool.multi_asset.as_mut().unwrap();
        let sell_token = state.assets[sell].token.clone();
        let buy_token = state.assets[1 - sell].token.clone();
        let ng = state.curve_ng.as_mut().unwrap();
        let after_ng = observed
            .multi_asset
            .as_ref()
            .unwrap()
            .curve_ng
            .as_ref()
            .unwrap();
        ng.timestamp = after_ng.timestamp;
        ng.block_number = after_ng.block_number;
        ng.block_hash.clone_from(&after_ng.block_hash);
        let outcome = xone_protocol_math::multi_asset::quote_exact_in_tokens(
            &pool,
            &evidence.requested_input,
            &sell_token,
            &buy_token,
        )
        .unwrap();
        assert_eq!(outcome.amount_out, trade.amount_out);
        assert_eq!(outcome.consumed_in, evidence.requested_input);
        assert_eq!(outcome.next_pool, *observed);
        let inverse = xone_protocol_math::multi_asset::quote_exact_out_tokens(
            &pool,
            &trade.amount_out,
            &sell_token,
            &buy_token,
        )
        .unwrap();
        assert!(inverse.consumed_in <= evidence.requested_input);
        assert_eq!(inverse.next_pool, *observed);
        check_http(
            &api,
            Quote {
                sell: sell_token,
                buy: buy_token,
                amount_in: evidence.requested_input,
                amount_out: trade.amount_out,
            },
        )
        .await;
    }
}

async fn check_mainnet_quotes(
    raw: &str,
    address: &str,
    adapter: &str,
    oracles: usize,
    shares: usize,
) {
    let evidence: Evidence = serde_json::from_str(raw).unwrap();
    let wire = hex::decode(evidence.protobuf_hex).unwrap();
    let snapshot = snapshot_from_proto(OnlineSnapshot::decode(wire.as_slice()).unwrap()).unwrap();
    assert_eq!(snapshot.reference.block.number_or_slot, 26_520_230);
    assert_eq!(
        snapshot.reference.block.hash,
        "0x90baaf64801df21ddbd23ac8181dea6efc92824b9430e200438d15b5e463f28c"
    );
    let pool = &snapshot.pools[0];
    assert_eq!(pool.pool_id, address);
    assert_eq!(pool.adapter_version, adapter);
    let ng = pool
        .multi_asset
        .as_ref()
        .unwrap()
        .curve_ng
        .as_ref()
        .unwrap();
    assert_eq!(ng.oracle_rates.len(), oracles);
    assert_eq!(ng.erc4626_rates.len(), shares);
    if adapter == xone_domain::curve_ng_state::REBASING_ADAPTER {
        assert_eq!(ng.rebasing_token_indices, [1]);
        assert_eq!(ng.live_balances.len(), 2);
        let mut invalid = pool.clone();
        invalid
            .multi_asset
            .as_mut()
            .unwrap()
            .curve_ng
            .as_mut()
            .unwrap()
            .live_balances[1] = Amount::zero();
        assert!(invalid.validate().is_err());
    }
    if oracles > 0 {
        let mut invalid = pool.clone();
        let rate = &mut invalid
            .multi_asset
            .as_mut()
            .unwrap()
            .curve_ng
            .as_mut()
            .unwrap()
            .oracle_rates[0];
        rate.observed_rate = Amount::zero();
        assert!(invalid.validate().is_err());
    }
    let api = mainnet_api(snapshot);
    assert_eq!(evidence.quotes.len(), 8);
    for quote in evidence.quotes {
        check_http(&api, quote).await;
    }
}

fn mainnet_api(snapshot: xone_domain::Snapshot) -> Api {
    let mut config = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    config.token = "curve-ng-mainnet-test".into();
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
    api
}

async fn check_http(api: &Api, quote: Quote) {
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
