use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use tower::ServiceExt;
use xone_config::{InfinityExecutionConfig, V4ExecutionConfig};
use xone_domain::{scope_hash, singleton::SingletonAdvancedState, Snapshot};

async fn http(api: &Api, path: &str, body: Option<&Value>) -> Value {
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .uri(path)
                .method(if body.is_some() { "POST" } else { "GET" })
                .header("authorization", format!("Bearer {}", api.config.token))
                .header("content-type", "application/json")
                .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(status, 200, "{body}");
    body
}

// Keep the original bank and reference amounts. For CL, assign the zero
// address to currency0 and recompute its advanced pool key. Executor
// addresses/digests are controlled inputs, not RPC deployment evidence.
fn fixture(protocol: &str, zero_for_one: bool) -> (Api, Pool, Value) {
    let fixture = if protocol == INFINITY_BIN {
        "infinity-bin"
    } else {
        "singleton"
    };
    let corpus: Value = serde_json::from_slice(
        &std::fs::read(format!("../../test/contracts/{fixture}-exact-out.json")).unwrap(),
    )
    .unwrap();
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["pool"]["protocol"] == protocol
                && c["zeroForOne"] == zero_for_one
                && c["passed"] == true
                && c["target"] == "1000"
        })
        .unwrap();
    let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "local-singleton-build".into();
    config.config.routing.max_state_age_ms = 315360000000;
    config.config.routing.quote_ttl_ms = 60000;
    config.config.api.quote_timeout_ms = 30000;
    config.config.chains[0].rpc_urls = vec!["http://127.0.0.1:8545".into()];
    config.config.chains[0].genesis_hash = format!("0x{:064x}", 1);
    let mut transaction = V4ExecutionConfig {
        executor: format!("0x{:040x}", 20),
        executor_code_sha256: "ab".repeat(32),
        token_code_sha256: BTreeMap::new(),
    };
    let (manager, vault, vault_code_sha256) = if let Some(bin) = &pool.infinity_bin {
        bank.reference.block.number_or_slot = bin.block_number;
        bank.reference.block.timestamp_ms = bin.timestamp * 1000;
        bank.reference.block.hash = bin.block_hash.clone();
        transaction
            .token_code_sha256
            .insert(pool.token0.clone(), bin.token0_code_sha256.clone());
        transaction
            .token_code_sha256
            .insert(pool.token1.clone(), bin.token1_code_sha256.clone());
        (
            bin.manager.clone(),
            bin.vault.clone(),
            bin.vault_code_sha256.clone(),
        )
    } else {
        let snapshot = pool.singleton_cl.take().unwrap();
        let mut advanced = SingletonAdvancedState {
            protocol: protocol.to_owned(),
            currency0: ZERO_ADDRESS.to_owned(),
            currency1: pool.token1.clone(),
            key_fee: snapshot.lp_fee,
            snapshot_block_hash: bank.reference.block.hash.clone(),
            snapshot,
            hook_model: String::new(),
        };
        advanced.snapshot.pool_id = advanced.key_id().unwrap();
        let manager = advanced.snapshot.manager.clone();
        pool.token0 = advanced.currency0.clone();
        pool.pool_id = format!("{manager}/{}", advanced.snapshot.pool_id);
        pool.protocol.push_str("-advanced");
        pool.adapter_version = xone_domain::protocols::protocol(&pool.protocol)
            .unwrap()
            .adapter
            .into();
        pool.singleton_advanced = Some(advanced);
        transaction
            .token_code_sha256
            .insert(pool.token1.clone(), "cd".repeat(32));
        (
            manager,
            format!("0x{:040x}", 21),
            "41e153c88b63adef8484268a24d4d5b1ed96587fc5d380022ec5feee842d088e".into(),
        )
    };
    if pool.protocol == PROFILE {
        config
            .config
            .api
            .v4_execution
            .insert(pool.chain_key.clone(), transaction);
    } else {
        config
            .config
            .api
            .infinity_execution
            .entry(pool.chain_key.clone())
            .or_default()
            .insert(
                manager,
                InfinityExecutionConfig {
                    transaction,
                    vault,
                    vault_code_sha256,
                },
            );
    }
    bank.pools = vec![pool.clone()];
    bank.reference.scope_hash = scope_hash(&bank.pools).unwrap();
    bank.reference.adapter_set_hash = hash(&[&pool.adapter_version]).unwrap();
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(bank).unwrap();
    (api, pool, case["requiredInput"].clone())
}

#[tokio::test]
async fn singleton_templates_bind_native_refunds_and_token_approval() {
    for (name, protocol, zero) in [
        ("v4", "uniswap-v4", true),
        ("infinity-cl", "pancake-infinity-cl", false),
        ("infinity-bin", INFINITY_BIN, true),
    ] {
        let (api, pool, required) = fixture(protocol, zero);
        let (executor, tokens) = configuration(&api.config.config.api, &pool).unwrap();
        let options = http(&api, "/v1/quote-options", None).await;
        let chain = &options["chains"][0];
        let metadata = &chain["pools"][0]["execution"]["singleton"];
        assert_eq!(metadata["executor"], executor.address);
        assert_eq!(metadata["poolStateHash"], hash(&pool).unwrap());
        let caller = format!("0x{:040x}", 51);
        let (sell, buy) = if zero {
            (&pool.token0, &pool.token1)
        } else {
            (&pool.token1, &pool.token0)
        };
        for exact_out in [false, true] {
            let mut request = json!({
                "chainKey":pool.chain_key, "verification":"FAST", "slippageBps":100,
                "caller":caller, "recipient":format!("0x{:040x}",52),
                "sellToken":sell, "buyToken":buy
            });
            let path = if exact_out {
                request["kind"] = "EXACT_OUT".into();
                request["buyAmount"] = "1000".into();
                request["maxSellAmount"] = "2000".into();
                "/v1/quote-exact-out"
            } else {
                request["kind"] = "EXACT_IN".into();
                request["sellAmount"] = required.clone();
                "/v1/quote"
            };
            let quote = http(&api, path, Some(&request)).await;
            assert_eq!(quote["consumedIn"], required);
            assert_eq!(quote["grossBuyAmount"], "1000");
            let id = quote["quoteId"].as_str().unwrap();
            let (bound, context) = if exact_out {
                let mut cached = api.exact_out_cache.lock().unwrap()[id].clone();
                let bound = replay_exact_out(&cached, executor).unwrap();
                std::sync::Arc::make_mut(&mut cached.response)["routeSettlementHash"] = "changed".into();
                assert!(replay_exact_out(&cached, executor).is_err());
                (bound, cached.plan.context)
            } else {
                let mut cached = api.cache.lock().unwrap()[id].clone();
                let bound = replay_exact_in(&cached, executor).unwrap();
                std::sync::Arc::make_mut(&mut cached.response)["grossBuyAmount"] = "1".into();
                assert!(replay_exact_in(&cached, executor).is_err());
                (bound, cached.plan.context)
            };
            let plan = quote["planHash"].as_str().unwrap();
            let kind = request["kind"].as_str().unwrap();
            let view = api.replica.view(&pool.chain_key).unwrap();
            crate::execution_binding::verify(id, &view, &context, plan, &quote).unwrap();
            check_binding(&quote, plan, kind, &bound, None).unwrap();
            let mut altered = quote.clone();
            altered["minBuyAmount"] = "1".into();
            assert!(check_binding(&altered, plan, kind, &bound, None).is_err());
            assert!(check_binding(&quote, plan, kind, &bound, Some(&json!({}))).is_err());
            let build = template(&quote, &context, &bound, tokens, None).unwrap();
            let limit = &quote[if exact_out {
                "maxSellAmount"
            } else {
                "sellAmount"
            }];
            assert_eq!(build["binding"]["input_limit"], *limit);
            assert_eq!(build["binding"]["output_limit"], quote["minBuyAmount"]);
            assert_eq!(build["bindingHash"], bound.binding_hash);
            assert_eq!(build["tokenCodeSha256"], metadata["tokenCodeSha256"]);
            assert_eq!(build["executionBindingHash"], quote["executionBindingHash"]);
            assert_eq!(build["costsHash"], hash(&quote["costs"]).unwrap());
            assert_eq!(build["executorFee"], json!({"amount":"0","recipient":null}));
            if sell == ZERO_ADDRESS {
                assert_eq!(build["transaction"]["value"], *limit);
                assert!(build["callerApproval"].is_null());
                if exact_out {
                    assert_ne!(*limit, required);
                    assert_eq!(build["nativeRefund"]["recipient"], caller);
                    assert_eq!(build["nativeRefund"]["paidLimit"], *limit);
                } else {
                    assert!(build["nativeRefund"].is_null());
                }
            } else {
                assert_eq!(build["transaction"]["value"], "0");
                assert!(build["nativeRefund"].is_null());
                let approval = &build["callerApproval"];
                assert_eq!(approval["spender"], executor.address);
                assert_eq!(approval["owner"], caller);
                assert_eq!(approval["token"], *sell);
                assert_eq!(approval["requiredInput"], *limit);
                assert_eq!(approval["status"], "UNKNOWN");
            }
            let mut unsigned = build.clone();
            unsigned.as_object_mut().unwrap().remove("buildHash");
            assert_eq!(build["buildHash"], hash(&unsigned).unwrap());
            if let Some(dir) = std::env::var_os("XONE_SINGLE_BROWSER_DIR") {
                let suffix = if exact_out { "exact-out" } else { "exact-in" };
                let path = std::path::PathBuf::from(dir).join(format!("{name}-{suffix}.json"));
                let file = std::fs::File::create_new(path).unwrap();
                serde_json::to_writer(file,&json!({"request":request,"quote":quote,"build":build,"chain":chain,"caller":caller})).unwrap();
            }
        }
    }
}
