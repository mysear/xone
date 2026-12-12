use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use prost::Message;
use tower::ServiceExt;
use xone_domain::{wire::OnlineSnapshot, wire_conversion::snapshot_from_proto};

async fn http(api: &Api, path: &str, body: Option<&Value>) -> Value {
    let reply = api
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
    let status = reply.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(reply.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!(status, 200, "{value}");
    value
}

// A fixed Ethereum pool snapshot and reference amounts. The local executor
// address exercises template construction only, not a deployment or RPC check.
#[tokio::test]
async fn curve_ng_snapshot_binds_both_coin_orders() {
    let evidence: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/curve_ng_erc4626_mainnet.json"
    ))
    .unwrap();
    let bytes = hex::decode(evidence["protobuf_hex"].as_str().unwrap()).unwrap();
    let snapshot = snapshot_from_proto(OnlineSnapshot::decode(bytes.as_slice()).unwrap()).unwrap();
    let pool = &snapshot.pools[0];
    let pool_id = pool.pool_id.clone();
    let executor = format!("0x{:040x}", 20);
    let caller = format!("0x{:040x}", 51);
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "local-curve-ng-template-test".into();
    let chain = &mut config.config.chains[0];
    chain.key = pool.chain_key.clone();
    chain.genesis_hash = format!("0x{:064x}", 1);
    chain.rpc_urls = vec!["http://127.0.0.1:8545".into()];
    config
        .config
        .api
        .curve_ng_execution
        .entry(pool.chain_key.clone())
        .or_default()
        .insert(pool_id.clone(), executor.clone());
    config.config.routing.max_state_age_ms = 315_360_000_000;
    config.config.routing.max_hops = 1;
    config.config.routing.max_splits = 1;
    config.config.api.quote_timeout_ms = 30000;
    config.config.routing.quote_ttl_ms = 60000;
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let options = http(&api, "/v1/quote-options", None).await;
    let chain = &options["chains"][0];
    let meta = &chain["pools"][0]["execution"]["curveNg"];
    assert_eq!(meta["executor"], executor);
    for (index, sell) in [(2, 0), (6, 1)] {
        let reference = &evidence["quotes"][index];
        let request = json!({
            "chainKey":"evm:1", "kind":"EXACT_IN", "caller":caller, "recipient":format!("0x{:040x}",52),
            "sellToken":reference["sell"], "buyToken":reference["buy"], "sellAmount":reference["amount_in"],
            "verification":"FAST", "slippageBps":100, "constraints":{"maxHops":1}
        });
        let quote = http(&api, "/v1/quote", Some(&request)).await;
        assert_eq!(quote["grossBuyAmount"], reference["amount_out"]);
        let id = quote["quoteId"].as_str().unwrap();
        let cache = api.cache.lock().unwrap();
        let cached = &cache[id];
        let plan = &cached.plan;
        crate::execution_binding::verify(id, &cached.view, &plan.context, &plan.plan_hash, &quote)
            .unwrap();
        let bound = curve_ng::bind(plan, &cached.view.pools, &executor).unwrap();
        check_allocation(&quote, plan, &bound).unwrap();
        for field in [
            "consumedIn",
            "grossBuyAmount",
            "minBuyAmount",
            "sellAmount",
            "refund",
        ] {
            let mut changed = quote.clone();
            changed[field] = "1".into();
            assert!(check_allocation(&changed, plan, &bound).is_err(), "{field}");
        }
        assert_eq!(bound.pool, pool_id);
        assert_eq!(meta["poolCodeSha256"], bound.pool_code_sha256);
        assert_eq!(bound.sell_index, sell);
        assert_eq!(bound.buy_index, 1 - sell);
        assert_eq!(meta["assets"][sell], reference["sell"]);
        assert_eq!(meta["assets"][1 - sell], reference["buy"]);
        let build = template(&quote, &plan.context, &bound).unwrap();
        assert_eq!(build["executionBindingHash"], quote["executionBindingHash"]);
        assert_eq!(build["costsHash"], hash(&quote["costs"]).unwrap());
        assert_eq!(build["bindingHash"], hash(&build["binding"]).unwrap());
        assert_eq!(build["callerApproval"]["status"], "UNKNOWN");
        assert_eq!(build["callerApproval"]["spender"], executor);
        assert_eq!(
            build["callerApproval"]["requiredInput"],
            request["sellAmount"]
        );
        assert_eq!(build["callerApproval"]["token"], reference["sell"]);
        if sell == 1 {
            if let Some(dir) = std::env::var_os("XONE_SINGLE_BROWSER_DIR") {
                let file =
                    std::fs::File::create_new(std::path::PathBuf::from(dir).join("curve-ng.json"))
                        .unwrap();
                serde_json::to_writer(file, &json!({"chain":chain, "request":request, "quote":quote, "build":build, "caller":caller})).unwrap();
            }
        }
    }
}
