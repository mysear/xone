use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use tower::ServiceExt;
use xone_domain::{
    scope_hash,
    trident::{ContractIdentity, ADAPTER, PROFILE},
    Amount, Snapshot,
};
use xone_execution_preparation::evm_rpc::TridentSimulation;

fn address(n: u8) -> String {
    format!("0x{n:040x}")
}

fn fixture(multi: bool) -> (Api, trident::Executor) {
    let identity = |n: u8| ContractIdentity {
        address: address(n),
        code_sha256: format!("{n:064x}"),
    };
    let executor = trident::Executor {
        contract: identity(20),
        factory: identity(21),
        master_deployer: identity(22),
        bento_box: identity(23),
        exact_out: true,
    };
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    bank.pools.truncate(1);
    let pool = &mut bank.pools[0];
    pool.token0 = address(31);
    pool.token1 = address(32);
    pool.reserve0 = Amount::zero();
    pool.reserve1 = Amount::zero();
    pool.protocol = PROFILE.into();
    pool.adapter_version = ADAPTER.into();
    pool.fee_numerator = 30;
    pool.fee_denominator = 10_000;
    let token = |n| {
        json!({
            "token_code_sha256":identity(n).code_sha256,
            "reserve_shares":"1000000","balance_shares":"1000000",
            "elastic":if multi && n == 32 { "6000000" } else { "3000000" },
            "base":"3000000","liquid_balance":"3000000",
            "price_cumulative_last":"0"
        })
    };
    pool.trident_constant_product = Some(
        serde_json::from_value(json!({
            "pool_code_sha256":identity(1).code_sha256, "factory":executor.factory,
            "master_deployer":executor.master_deployer, "bento_box":executor.bento_box,
            "tokens":[token(31),token(32)], "fee":30, "twap":false, "block_timestamp_last":0,
            "block_hash":bank.reference.block.hash, "timestamp_ms":bank.reference.block.timestamp_ms
        }))
        .unwrap(),
    );
    if multi {
        let mut second = pool.clone();
        second.pool_id = address(2);
        second.token0 = address(30);
        let state = second.trident_constant_product.as_mut().unwrap();
        state.tokens[0] = serde_json::from_value(token(30)).unwrap();
        state.pool_code_sha256 = identity(2).code_sha256;
        state.twap = true;
        state.block_timestamp_last = (state.timestamp_ms / 1000 - 1).try_into().unwrap();
        bank.pools.push(second);
    }
    bank.reference.scope_hash = scope_hash(&bank.pools).unwrap();
    bank.reference.adapter_set_hash = hash(&[ADAPTER]).unwrap();
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "local-trident-quote-build-test".into();
    config.config.chains[0].rpc_urls = vec!["http://127.0.0.1:8545".into()];
    config.config.chains[0].genesis_hash = format!("0x{:064x}", 1);
    config.config.api.quote_timeout_ms = 30000;
    config.config.routing.quote_ttl_ms = 60000;
    config
        .config
        .api
        .trident_execution
        .entry("evm:31337".into())
        .or_default()
        .insert(executor.factory.address.clone(), executor.clone());
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(bank).unwrap();
    (api, executor)
}

async fn http(api: &Api, path: &str, body: Option<Value>) -> Value {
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

#[tokio::test]
async fn quote_to_template_preserves_limits_and_exact_approval() {
    check_template(false).await;
    check_template(true).await;
}

fn check_share_path(quote: &Value, exact_out: bool) {
    // The middle token has two atoms per share. Neither hop converts
    // these intermediate shares to atoms or redeposits them.
    let swap = |input: u128| input * 9970 * 1_000_000 / (10_000_000_000 + input * 9970);
    let input: u128 = quote["consumedIn"].as_str().unwrap().parse().unwrap();
    let middle = swap(input);
    assert_eq!(quote["grossBuyAmount"], swap(middle).to_string());
    assert_eq!(
        quote["executionBinding"]["touchedPoolIds"],
        json!([address(1), address(2)])
    );
    let row = &quote["routeSettlements"][0];
    if exact_out {
        let hops = &row["hops"];
        assert_eq!(hops[0]["outputUnit"], "bentobox-share");
        assert_eq!(hops[1]["inputUnit"], "bentobox-share");
        assert_eq!(hops[0]["amountDelivered"], middle.to_string());
        assert_eq!(hops[0]["nextHopInput"], middle.to_string());
        assert_eq!(hops[1]["amountIn"], middle.to_string());
        assert!(swap(swap(input - 1)) < 1000);
    } else {
        assert_eq!(
            row["amountUnits"],
            json!(["token-atom", "bentobox-share", "token-atom"])
        );
        assert_eq!(row["amounts"][1], middle.to_string());
    }
}

async fn check_template(multi: bool) {
    let (api, executor) = fixture(multi);
    let options = http(&api, "/v1/quote-options", None).await;
    let chain = &options["chains"][0];
    let execution = &chain["pools"][0]["execution"];
    assert_eq!(execution["tridentExecutor"], json!(executor));
    assert_eq!(execution["tridentTwap"], false);
    let caller = address(51);
    for exact_out in [false, true] {
        let mut request = json!({
            "chainKey":"evm:31337", "verification":"FAST", "slippageBps":100,
            "caller":caller, "recipient":address(52),
            "sellToken":address(31), "buyToken":address(if multi { 30 } else { 32 })
        });
        let path = if exact_out {
            request["kind"] = "EXACT_OUT".into();
            request["buyAmount"] = "1000".into();
            request["maxSellAmount"] = "2000".into();
            "/v1/quote-exact-out"
        } else {
            request["kind"] = "EXACT_IN".into();
            request["sellAmount"] = "1000".into();
            "/v1/quote"
        };
        let quote = http(&api, path, Some(request)).await;
        let id = quote["quoteId"].as_str().unwrap();
        let (bound, settlement) = if exact_out {
            let cache = api.exact_out_cache.lock().unwrap();
            let cached = &cache[id];
            let plan = &cached.plan;
            let rows = crate::exact_out::route_settlements(&plan.allocation).unwrap();
            let digest = crate::exact_out::settlement_hash(&plan.plan_hash, &rows).unwrap();
            (
                trident::bind_exact_out(plan, &cached.view.pools, &executor).unwrap(),
                (rows, digest),
            )
        } else {
            let cache = api.cache.lock().unwrap();
            let cached = &cache[id];
            let plan = &cached.plan;
            let rows = crate::replay_exact_in_settlements(
                &cached.view.pools,
                &plan.allocation,
                Some(xone_routing::Funds {
                    sender: &caller,
                    recipient: &plan.context.recipient,
                }),
                || true,
            )
            .unwrap()
            .unwrap();
            let digest = crate::exact_in_settlement_hash(&plan.plan_hash, &rows).unwrap();
            (
                trident::bind_exact_in(plan, &cached.view.pools, &executor).unwrap(),
                (rows, digest),
            )
        };
        assert_eq!(execution["tridentPoolHash"], bound.pool_state_hashes[0]);
        let mut dependencies = execution["tridentCodeDependencies"].clone();
        if multi {
            check_share_path(&quote, exact_out);
            let second = &chain["pools"][1]["execution"];
            assert_eq!(second["tridentTwap"], true);
            assert_eq!(second["tridentPoolHash"], bound.pool_state_hashes[1]);
            dependencies.as_object_mut().unwrap().extend(
                second["tridentCodeDependencies"]
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            let encoded_hops = format!("{:064x}{:064x}{:064x}{:064x}", 1, 0, 2, 1);
            assert!(bound.transaction.data.ends_with(&encoded_hops));
        }
        assert_eq!(dependencies, json!(bound.code_dependencies));
        let plan_hash = quote["planHash"].as_str().unwrap();
        check_order(&quote, plan_hash, &bound, &settlement).unwrap();
        let limit = if exact_out {
            "maxSellAmount"
        } else {
            "sellAmount"
        };
        for field in [
            limit,
            "planHash",
            "kind",
            "routeSettlements",
            "routeSettlementHash",
            "minBuyAmount",
            "consumedIn",
            "grossBuyAmount",
            "refund",
        ] {
            let mut changed = quote.clone();
            changed[field] = Value::Null;
            assert!(
                check_order(&changed, plan_hash, &bound, &settlement).is_err(),
                "{field}"
            );
        }
        // Simulated fixture observations, no RPC or deployed runtime claim.
        let build = template(
            &quote,
            &bound,
            TridentObservation {
                allowance: bound.quoted_input.clone(),
                balance: bound.input.clone(),
                simulation: Some(TridentSimulation {
                    spent: bound.quoted_input.clone(),
                    received: bound.quoted_output.clone(),
                }),
                gas_estimate: None,
            },
        )
        .unwrap();
        let approval = &build["callerApproval"];
        assert_eq!(approval["token"], address(31));
        assert_eq!(approval["owner"], caller);
        assert_eq!(approval["spender"], executor.contract.address);
        assert_eq!(approval["requiredInput"], quote[limit]);
        assert_eq!(
            approval["status"],
            if exact_out {
                "APPROVAL_REQUIRED"
            } else {
                "SUFFICIENT"
            }
        );
        assert_eq!(build["executionBindingHash"], quote["executionBindingHash"]);
        assert_eq!(build["costsHash"], hash(&quote["costs"]).unwrap());
        assert_eq!(build["executorFee"], json!({"amount":"0","recipient":null}));
        let mut unsigned = build.clone();
        unsigned.as_object_mut().unwrap().remove("buildHash");
        assert_eq!(build["buildHash"], hash(&unsigned).unwrap());
        if let Some(dir) = std::env::var_os("XONE_TRIDENT_BROWSER_DIR") {
            let name = if exact_out {
                "exact-out.json"
            } else {
                "exact-in.json"
            };
            let prefix = if multi { "multi-" } else { "" };
            let file = std::fs::File::create_new(
                std::path::PathBuf::from(dir).join(format!("{prefix}{name}")),
            )
            .unwrap();
            serde_json::to_writer(
                file,
                &json!({"build":build,"quote":quote,"chain":chain,"caller":caller}),
            )
            .unwrap();
        }
    }
}
