use super::*;
use axum::{body::to_bytes, http::Request as HttpRequest};
use tower::ServiceExt;
use xone_domain::{scope_hash, v3};
#[path = "../../tests/support/prepared_signing.rs"]
mod prepared_signing;

#[path = "pancake_rpc.rs"]
mod pancake_rpc;
use pancake_rpc::Mode;

async fn post(api: &Api, uri: &str, payload: &Value, authorized: bool) -> (StatusCode, Value) {
    let mut request = HttpRequest::post(uri).header("content-type", "application/json");
    if authorized {
        request = request.header("authorization", format!("Bearer {}", api.config.token));
    }
    let response = api
        .handler()
        .oneshot(
            request
                .body(axum::body::Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let json =
        serde_json::from_slice(&to_bytes(response.into_body(), 2 << 20).await.unwrap()).unwrap();
    (status, json)
}

#[test]
fn pancake_native_router_balance_error_maps_to_unprocessable() {
    assert_eq!(
        failure(err("EVM_PANCAKE_V3_ROUTER_NATIVE_BALANCE")).status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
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
    let tokens = pancake_rpc::set_codes(&mut pool);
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
    let rpc = pancake_rpc::serve(&pool, &snapshot.reference).await;
    config.config.chains[0].rpc_urls = vec![rpc.url.clone()];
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
    let fees = json!({"gas_limit":"500000","max_fee_per_gas":"3000000000",
        "max_priority_fee_per_gas":"1000000000","max_network_fee":"1500000000000000"});
    for (sell, buy, direction) in [
        (&pool.token0, &pool.token1, "forward"),
        (&pool.token1, &pool.token0, "reverse"),
    ] {
        for exact_out in [false, true] {
            let mut request = json!({
                "chainKey":pancake_v3::CHAIN, "caller":caller, "recipient":format!("0x{:040x}",52),
                "slippageBps":50,"verification":"FAST","constraints":{"maxHops":1},
                "sellToken":sell,"buyToken":buy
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
            let id = quote["quoteId"].as_str().unwrap();
            let prepare = format!("/v1/quotes/{id}/prepare-evm");
            let capture = |prepared: &Value, state: &str| {
                if let Some(dir) = std::env::var_os("XONE_PANCAKE_PREP_DIR") {
                    let kind = if exact_out { "out" } else { "in" };
                    let file = std::fs::File::create_new(
                        std::path::PathBuf::from(dir)
                            .join(format!("pancake-{kind}-{direction}-{state}.json")),
                    )
                    .unwrap();
                    serde_json::to_writer(file,&json!({"quote":quote,"request":request,"chain":chain,"fees":fees,"prepared":prepared})).unwrap();
                }
            };
            for (mode, error) in [
                (Mode::ControlError, "EVM_RPC_METHOD_FAILED"),
                (Mode::Lm, "PANCAKE_LM_POOL_UNSUPPORTED"),
                (Mode::Mismatch, "EVM_PANCAKE_V3_SETTLEMENT_MISMATCH"),
                (Mode::NonceChanged, "PREPARATION_EVM_NONCE_CHANGED"),
            ] {
                rpc.expect(&quote, &binding, mode);
                let (status, rejected) = post(&api, &prepare, &fees, true).await;
                assert_eq!(rejected["error"], error);
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert!(rejected.get("unsignedTransaction").is_none());
            }
            rpc.expect(&quote, &binding, Mode::Ready);
            let before = rpc.swap_calls();
            let (status, p) = post(&api, &prepare, &fees, true).await;
            assert_eq!(status, StatusCode::OK, "{:?}", p["error"]);
            assert_eq!(rpc.swap_calls(), before + 1);
            assert_eq!(p["ready"], true);
            assert_eq!(p["binding"], binding);
            assert_eq!(
                p["rpcPreparation"]["rpc_observation"]["sameCalldataReturnChecked"],
                true
            );
            assert_eq!(p["transaction"]["data"], binding["transaction"]["data"]);
            assert_eq!(p["productionReady"], false);
            capture(&p, "ready");
            let selected = preparation::select(&api, id).unwrap();
            assert!(selected.prepared().unwrap().worker_input().is_err());
            let digest = p["preparationHash"].as_str().unwrap();
            let path = format!("/v1/quotes/{id}/preparations/{digest}/verify-evm");
            let signed = prepared_signing::signed_request(&p, &key);
            assert_eq!(
                post(&api, &path, &signed, false).await.0,
                StatusCode::UNAUTHORIZED
            );
            let (status, verified) = post(&api, &path, &signed, true).await;
            assert_eq!(status, StatusCode::OK, "{:?}", verified["error"]);
            assert_eq!(
                verified,
                json!({"quoteId":id,"preparationHash":digest,
            "transactionHash":signed["transactionHash"],"signer":caller,
            "signatureVerified":true,"templateMatched":true,"submitted":false,"productionReady":false})
            );
            rpc.expect(&quote, &binding, Mode::Allowance);
            let before = rpc.swap_calls();
            let (status, blocked) = post(&api, &prepare, &fees, true).await;
            assert_eq!(status, StatusCode::OK, "{:?}", blocked["error"]);
            assert_eq!(blocked["ready"], false);
            assert_eq!(blocked["blockers"], json!(["EVM_APPROVAL_REQUIRED"]));
            assert_eq!(
                blocked["rpcPreparation"]["rpc_observation"]["sameCalldataReturnChecked"],
                false
            );
            assert!(blocked["unsignedTransaction"].is_null() && blocked["transaction"].is_null());
            assert_eq!(rpc.swap_calls(), before);
            capture(&blocked, "allowance");
            let (status, expired) = post(&api, &path, &signed, true).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(expired["error"], "EVM_PREPARATION_UNKNOWN_OR_REPLACED");
            if direction != "forward" {
                continue;
            }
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
}
