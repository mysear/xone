use super::*;
use axum::{body::to_bytes, http::Request as HttpRequest};
use tower::ServiceExt;
use xone_domain::{scope_hash, v3};
#[path = "../../tests/support/prepared_signing.rs"]
mod prepared_signing;

// Exercise the signature boundary with the actual bound Pancake calldata
// and a synthetic fee envelope. No live BSC funding observation is implied.
async fn verify_pancake_cache(
    api: &Api,
    quote: &Value,
    binding: &Value,
    key: &secp256k1::SecretKey,
) {
    use alloy_rlp::{Encodable, Header};
    let tx = &binding["transaction"];
    let bytes = |field: &str| hex::decode(&tx[field].as_str().unwrap()[2..]).unwrap();
    let mut fields = Vec::new();
    for n in [56u64, 1, 2, 3, 500_000] {
        n.encode(&mut fields);
    }
    bytes("to").as_slice().encode(&mut fields);
    0u8.encode(&mut fields);
    bytes("data").as_slice().encode(&mut fields);
    fields.push(0xc0);
    let mut wire = vec![2];
    Header {
        list: true,
        payload_length: fields.len(),
    }
    .encode(&mut wire);
    wire.extend(fields);
    let wire = format!("0x{}", hex::encode(wire));
    let request = prepared_signing::signed_request(&json!({"unsignedTransaction":wire}), key);
    let digest = hash(&wire).unwrap();
    let prepared = Prepared::store(
        api,
        digest.clone(),
        "f".repeat(64),
        Payload::VerifyOnly(wire),
    )
    .unwrap();
    assert!(prepared.worker_input().is_err());
    let id = quote["quoteId"].as_str().unwrap();
    if quote["kind"] == "EXACT_OUT" {
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .evm_preparation = Some(prepared);
    } else {
        api.cache
            .lock()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .evm_preparation = Some(prepared);
    }
    let response = api
        .handler()
        .oneshot(
            HttpRequest::post(format!("/v1/quotes/{id}/preparations/{digest}/verify-evm"))
                .header("authorization", format!("Bearer {}", api.config.token))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(request.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let verified: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::OK, "{:?}", verified["error"]);
    assert_eq!(verified["signer"], tx["from"]);
    assert_eq!(verified["transactionHash"], request["transactionHash"]);
    assert_eq!(verified["signatureVerified"], true);
    assert_eq!(verified["submitted"], false);
    assert_eq!(verified["productionReady"], false);
}

// A controlled no-LM execution profile, not a claim about a deployed pool.
// Keep the original tick ledger and amounts, derive its CREATE2 address using
// the BSC deployer, and initialize fee/oracle accumulators at the test block.
#[tokio::test]
async fn pancake_router_binds_both_single_directions() {
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../test/contracts/v3-exact-out.json")).unwrap();
    let case = vectors["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["protocol"] == pancake_v3::PROFILE && row["passed"] == true)
        .unwrap();
    let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    pool.chain_key = pancake_v3::CHAIN.into();
    pool.pool_id = "0x09e5bb45850ceb9a86cb85a1eccce6c36a697f31".into();
    let ts = case["block"]["timestamp_ms"].as_u64().unwrap();
    let state = pool.v3.as_mut().unwrap();
    state.factory = v3::PANCAKE_V3_BSC_FACTORY.into();
    state.factory_code_sha256 = v3::PANCAKE_V3_BSC_FACTORY_SHA256.into();
    state.swap_fees = Some(
        serde_json::from_value(json!({
            "fee_growth_global0_x128":"0","fee_growth_global1_x128":"0",
            "protocol_fees0":"0","protocol_fees1":"0",
            "ticks":state.ticks.iter().map(|t|json!({"tick":t.tick,
                "fee_growth_outside0_x128":"0","fee_growth_outside1_x128":"0"})).collect::<Vec<_>>()
        }))
        .unwrap(),
    );
    state.oracle = Some(
        serde_json::from_value(json!({
            "bank_unix_timestamp":ts/1000,"observation_index":0,
            "observation_cardinality":1,"observation_cardinality_next":1,
            "latest_observation":{"block_timestamp":ts/1000,"tick_cumulative":"0",
                "seconds_per_liquidity_cumulative_x128":"0"},
            "ticks":state.ticks.iter().map(|t|json!({"tick":t.tick,
                "tick_cumulative_outside":"0","seconds_per_liquidity_outside_x128":"0",
                "seconds_outside":0})).collect::<Vec<_>>()
        }))
        .unwrap(),
    );
    let tokens = BTreeMap::from([
        (pool.token0.clone(), "11".repeat(32)),
        (pool.token1.clone(), "22".repeat(32)),
    ]);
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.chain_key = pancake_v3::CHAIN.into();
    snapshot.reference.block.timestamp_ms = ts;
    snapshot.reference.adapter_set_hash = hash(&[&pool.adapter_version]).unwrap();
    snapshot.pools = vec![pool.clone()];
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "pancake-controlled-preparation-test".into();
    config.config.routing.max_state_age_ms = 315360000000;
    config.config.chains[0].key = pancake_v3::CHAIN.into();
    config.config.chains[0].genesis_hash = pancake_v3::GENESIS.into();
    config.config.chains[0].rpc_urls = vec!["http://127.0.0.1:8545".into()];
    config.config.api.pancake_v3_preparation = Some(xone_config::PancakeV3PreparationConfig {
        token_code_sha256: tokens.clone(),
        timeout_ms: 5000,
        max_calls: 64,
        max_response_bytes: 1 << 20,
    });
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let response = api
        .handler()
        .oneshot(
            HttpRequest::builder()
                .uri("/v1/quote-options")
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let options: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    let chain = &options["chains"][0];
    let router = &chain["pools"][0]["execution"]["evmRouter"];
    assert_eq!(router["pancakePoolHash"], hash(&pool).unwrap());
    let (key, caller) = prepared_signing::identity();
    for exact_out in [false, true] {
        let mut request = json!({
            "chainKey":pancake_v3::CHAIN, "caller":caller, "recipient":format!("0x{:040x}",52),
            "slippageBps":50,"verification":"FAST","constraints":{"maxHops":1},
            "sellToken":pool.token0,"buyToken":pool.token1
        });
        let (quote, binding, name) = if exact_out {
            request["kind"] = "EXACT_OUT".into();
            request["buyAmount"] = "10000".into();
            request["maxSellAmount"] = "20000".into();
            let q = api
                .quote_exact_out(serde_json::from_value(request.clone()).unwrap())
                .await
                .unwrap();
            let cache = api.exact_out_cache.lock().unwrap();
            let c = &cache[q["quoteId"].as_str().unwrap()];
            let bound = pancake_v3::bind_exact_out(&c.plan, &c.view.pools, &tokens).unwrap();
            assert_eq!(q["maxSellAmount"], json!(bound.required_input()));
            assert!(bound.transaction().data.starts_with("0xdb3e2198"));
            (q, bound.public_binding().unwrap(), "pancake-exact-out")
        } else {
            request["kind"] = "EXACT_IN".into();
            request["sellAmount"] = "10000".into();
            let q = api
                .quote(serde_json::from_value(request.clone()).unwrap())
                .await
                .unwrap();
            let cache = api.cache.lock().unwrap();
            let c = &cache[q["quoteId"].as_str().unwrap()];
            let bound = pancake_v3::bind_exact_in(&c.plan, &c.view.pools, &tokens).unwrap();
            assert_eq!(q["sellAmount"], json!(bound.required_input()));
            assert!(bound.transaction().data.starts_with("0x414bf389"));
            (q, bound.public_binding().unwrap(), "pancake-exact-in")
        };
        let mut body = binding.clone();
        body["binding_hash"] = "".into();
        assert_eq!(binding["binding_hash"], hash(&body).unwrap());
        assert_eq!(binding["executor"], router["executor"]);
        assert_eq!(binding["pool_state_hash"], router["pancakePoolHash"]);
        verify_pancake_cache(&api, &quote, &binding, &key).await;
        if let Some(dir) = std::env::var_os("XONE_API_EVM_PREPARATION_DIR") {
            let file = std::fs::File::create_new(
                std::path::PathBuf::from(dir).join(format!("{name}.json")),
            )
            .unwrap();
            serde_json::to_writer(
                file,
                &json!({"quote":quote,"binding":binding,"request":request,
                "chain":chain,"caller":caller}),
            )
            .unwrap();
        }
    }
}
