//! Read-only Arbitrum One poster fee estimate. Price the actual transaction
//! at snapshot H, separately from the local H+1 execution and balance ledger.
use num_bigint::BigUint;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use xone_config::ConfigSnapshot;
use xone_domain::{err, hash, Amount, Result};
use xone_execution_plan::Transaction;
use xone_simulation::evm_fixture::{StateAnchor, TransactionContext};

const CHAIN: &str = "evm:42161";
const NODE: &str = "0x00000000000000000000000000000000000000c8";
pub(crate) const SCOPE: &str = "LOCAL_EVM_WITH_ARBITRUM_L1_ESTIMATE";
const INVALID: &str = "ARBITRUM_FEE_EVIDENCE_INVALID";

fn parse<T: serde::de::DeserializeOwned>(v: &Value) -> Result<T> {
    serde_json::from_value(v.clone()).map_err(|_| err(INVALID))
}

fn call_params(response: &Value, anchor: &StateAnchor) -> Result<Value> {
    let tx: Transaction = parse(&response["transaction"])?;
    let ctx: TransactionContext = parse(&response["transactionContext"])?;
    if anchor.chain_key != CHAIN
        || tx.chain_key != CHAIN
        || ctx.chain_id != 42161
        || ctx.gas_limit == 0
        || tx.data.len() > 2 + 2 * 131072
        || response["costs"]["scope"] != "DECLARED_LOCAL_EVM_TRANSACTION"
        || response["verification"]["success"] != true
        || response["costs"]["balanceReconciliation"]["status"] != "MATCHED"
        || response["bindingHash"].as_str().is_none_or(str::is_empty)
        || response["bindingHash"] != response["costs"]["bindingHash"]
        || anchor.block_hash.len() != 66
        || anchor
            .block_hash
            .strip_prefix("0x")
            .is_none_or(|s| hex::decode(s).is_err())
    {
        return Err(err(INVALID));
    }
    xone_domain::protocols::validate_address(&tx.from)?;
    xone_domain::protocols::validate_address(&tx.to)?;
    let data = hex::decode(tx.data.strip_prefix("0x").ok_or_else(|| err(INVALID))?)
        .map_err(|_| err(INVALID))?;
    // NodeInterface.gasEstimateL1Component(address,bool,bytes), contractCreation=false.
    let selector = alloy_primitives::keccak256(b"gasEstimateL1Component(address,bool,bytes)");
    let encoded = format!(
        "0x{}{:0>64}{:064x}{:064x}{:064x}{}{}",
        hex::encode(&selector[..4]),
        &tx.to[2..],
        0,
        96,
        data.len(),
        &tx.data[2..],
        "00".repeat((32 - data.len() % 32) % 32)
    );
    let mut call = json!({"from":tx.from, "to":NODE, "data":encoded,
        "gas":format!("{:#x}",ctx.gas_limit), "value":format!("{:#x}",tx.value.0),
        "nonce":format!("{:#x}",ctx.nonce)});
    if let Some(priority) = ctx.max_priority_fee_per_gas {
        call["maxFeePerGas"] = format!("{:#x}", ctx.gas_price.0).into();
        call["maxPriorityFeePerGas"] = format!("{:#x}", priority.0).into();
    } else {
        call["gasPrice"] = format!("{:#x}", ctx.gas_price.0).into();
    }
    Ok(json!([call, {"blockHash":anchor.block_hash,"requireCanonical":true}]))
}

async fn rpc(
    client: &Client,
    url: &str,
    id: u64,
    method: &str,
    params: Value,
    limit: usize,
) -> Result<Value> {
    let attempt = xone_execution_preparation::rpc_meter::start(method, &params);
    let result = read_fee(client, url, id, method, params, limit).await;
    if let Some(attempt) = attempt {
        attempt.finish(result.as_ref().ok());
    }
    result
}

async fn read_fee(
    client: &Client,
    url: &str,
    id: u64,
    method: &str,
    params: Value,
    limit: usize,
) -> Result<Value> {
    let unavailable = |_| err("ARBITRUM_FEE_RPC_UNAVAILABLE");
    let mut response = client
        .post(url)
        .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
        .send()
        .await
        .map_err(unavailable)?;
    if !response.status().is_success() {
        return Err(err("ARBITRUM_FEE_RPC_UNAVAILABLE"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unavailable)? {
        if chunk.len() > limit - bytes.len() {
            return Err(err("ARBITRUM_FEE_RESPONSE_LIMIT"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let mut value: Value = serde_json::from_slice(&bytes).map_err(|_| err(INVALID))?;
    if value["jsonrpc"] != "2.0"
        || value["id"] != id
        || value.get("error").is_some()
        || value["result"].is_null()
    {
        return Err(err(INVALID));
    }
    Ok(value["result"].take())
}

fn decode(result: &Value) -> Result<(u64, Amount, Amount)> {
    let raw = result
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .filter(|s| s.len() == 192)
        .ok_or_else(|| err(INVALID))?;
    let bytes = hex::decode(raw).map_err(|_| err(INVALID))?;
    let gas = u64::try_from(BigUint::from_bytes_be(&bytes[..32])).map_err(|_| err(INVALID))?;
    let base = Amount(BigUint::from_bytes_be(&bytes[32..64]));
    let l1 = Amount(BigUint::from_bytes_be(&bytes[64..]));
    Ok((gas, base, l1))
}

fn evidence(
    response: &Value,
    anchor: &StateAnchor,
    config_hash: &str,
    gas: u64,
    base: &Amount,
    l1: &Amount,
) -> Result<(Value, Amount, Amount)> {
    if gas == 0
        || base == &Amount::zero()
        || l1 == &Amount::zero()
        || config_hash.is_empty()
        || anchor.base_fee_per_gas.as_ref() != Some(base)
    {
        return Err(err(INVALID));
    }
    let params = call_params(response, anchor)?;
    let debit: Amount = parse(&response["costs"]["payerNetNativeDebit"])?;
    let fee = Amount::checked(&base.0 * gas)?;
    let estimated = Amount::checked(&debit.0 + &fee.0)?;
    let mut quote = json!({"source":"ARBITRUM_NODE_INTERFACE_GAS_ESTIMATE_L1_COMPONENT_V1",
        "anchor":anchor,"configHash":config_hash,"bindingHash":response["bindingHash"],
        "requestHash":hash(&json!({"method":"eth_call","params":params,"transaction":response["transaction"],
            "transactionContext":response["transactionContext"]}))?,
        "gasEstimateForL1":gas.to_string(),"baseFee":base,"l1BaseFeeEstimate":l1});
    quote["estimateHash"] = hash(&(&quote, &fee, &estimated))?.into();
    Ok((quote, fee, estimated))
}

async fn fetch(
    url: &str,
    anchor: &StateAnchor,
    response: &Value,
    config_hash: &str,
) -> Result<(Value, Amount, Amount)> {
    let params = call_params(response, anchor)?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .map_err(|_| err("ARBITRUM_FEE_RPC_UNAVAILABLE"))?;
    let (chain, block, result) = tokio::try_join!(
        rpc(&client, url, 1, "eth_chainId", json!([]), 1024),
        rpc(
            &client,
            url,
            2,
            "eth_getBlockByNumber",
            json!([format!("{:#x}", anchor.block_number), false]),
            2 * 1024 * 1024
        ),
        rpc(&client, url, 3, "eth_call", params, 1024),
    )?;
    let (gas, base, l1) = decode(&result)?;
    if chain != "0xa4b1"
        || block["hash"] != anchor.block_hash
        || block["parentHash"] != anchor.parent_hash
        || block["number"] != format!("{:#x}", anchor.block_number)
        || block["timestamp"] != format!("{:#x}", anchor.timestamp)
        || block["baseFeePerGas"] != format!("{:#x}", base.0)
        || anchor
            .state_root
            .as_ref()
            .is_some_and(|root| block["stateRoot"] != *root)
        || anchor
            .base_fee_per_gas
            .as_ref()
            .is_some_and(|known| known != &base)
    {
        return Err(err("ARBITRUM_FEE_SOURCE_MISMATCH"));
    }
    let mut pinned = anchor.clone();
    pinned.base_fee_per_gas = Some(base.clone());
    evidence(response, &pinned, config_hash, gas, &base, &l1)
}

fn attach(response: &mut Value, (quote, fee, estimated): (Value, Amount, Amount)) {
    let costs = &mut response["costs"];
    costs["arbitrumFeeEstimate"] = quote;
    costs["l1DataNative"] = json!(fee);
    costs["estimatedPayerNetNativeDebit"] = json!(estimated);
    costs["chainFeeCompleteness"] = SCOPE.into();
    response["fees"]["chainFeeCompleteness"] = SCOPE.into();
}

pub(crate) async fn apply(
    config: &ConfigSnapshot,
    anchor: &StateAnchor,
    response: &mut Value,
    deadline: Instant,
) {
    if anchor.chain_key != CHAIN || response["verification"]["success"] != true {
        return;
    }
    let sim = &config.config.simulation;
    let Some(url) = &sim.arbitrum_fee_rpc_url else {
        response["costs"]["arbitrumFeeUnavailable"] = "ARBITRUM_FEE_NOT_CONFIGURED".into();
        return;
    };
    if !config.config.chains.iter().any(|c| {
        c.key == CHAIN && c.genesis_hash == anchor.genesis_hash && c.rpc_urls.contains(url)
    }) {
        response["costs"]["arbitrumFeeUnavailable"] = "ARBITRUM_FEE_SOURCE_MISMATCH".into();
        return;
    }
    let budget = (deadline.saturating_duration_since(Instant::now()) / 2)
        .min(Duration::from_millis(sim.timeout_ms));
    if budget.as_millis() == 0 {
        response["costs"]["arbitrumFeeUnavailable"] = "ARBITRUM_FEE_TIMEOUT".into();
        return;
    }
    match tokio::time::timeout(budget, fetch(url, anchor, response, &config.economic_hash)).await {
        Ok(Ok(proof)) => attach(response, proof),
        Ok(Err(e)) => response["costs"]["arbitrumFeeUnavailable"] = e.0.into(),
        Err(_) => response["costs"]["arbitrumFeeUnavailable"] = "ARBITRUM_FEE_TIMEOUT".into(),
    }
}

pub(crate) fn audited_debit(response: &Value) -> Result<Option<Amount>> {
    let costs = &response["costs"];
    let quote = &costs["arbitrumFeeEstimate"];
    if quote.is_null()
        && costs["chainFeeCompleteness"] == "LOCAL_EVM_ONLY"
        && costs["l1DataNative"].is_null()
        && costs["estimatedPayerNetNativeDebit"].is_null()
    {
        return Ok(None);
    }
    let gas = quote["gasEstimateForL1"]
        .as_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| err(INVALID))?;
    let (expected, fee, estimated) = evidence(
        response,
        &parse(&quote["anchor"])?,
        quote["configHash"].as_str().ok_or_else(|| err(INVALID))?,
        gas,
        &parse(&quote["baseFee"])?,
        &parse(&quote["l1BaseFeeEstimate"])?,
    )?;
    if quote != &expected
        || costs["chainFeeCompleteness"] != SCOPE
        || response["fees"]["chainFeeCompleteness"] != SCOPE
        || !costs["arbitrumFeeUnavailable"].is_null()
        || costs["l1DataNative"] != fee.to_string()
        || costs["estimatedPayerNetNativeDebit"] != estimated.to_string()
    {
        return Err(err(INVALID));
    }
    Ok(Some(estimated))
}

#[cfg(test)]
fn test_anchor() -> StateAnchor {
    StateAnchor {
        chain_key: CHAIN.into(),
        block_number: 100,
        block_hash: format!("0x{}", "ab".repeat(32)),
        parent_hash: format!("0x{}", "cd".repeat(32)),
        timestamp: 10,
        genesis_hash: format!("0x{}", "ef".repeat(32)),
        state_root: None,
        base_fee_per_gas: Some(Amount(1u8.into())),
    }
}

#[cfg(test)]
pub(crate) fn attach_test_estimate(response: &mut Value, l1: u64) {
    attach_test_estimate_at(response, l1, &test_anchor());
}

#[cfg(test)]
pub(crate) fn attach_test_estimate_at(response: &mut Value, l1: u64, anchor: &StateAnchor) {
    let mut anchor = anchor.clone();
    anchor.base_fee_per_gas = Some(Amount(1u8.into()));
    response["transaction"]["chain_key"] = CHAIN.into();
    response["transaction"]["to"] = format!("0x{}", "22".repeat(20)).into();
    if response["transaction"]["data"].is_null() {
        response["transaction"]["data"] = "0x12345678".into();
    }
    response["transaction"]["value"] = "0".into();
    response["transactionContext"] =
        json!({"nonce":1,"gas_limit":200000,"gas_price":"2","chain_id":42161});
    response["costs"]["scope"] = "DECLARED_LOCAL_EVM_TRANSACTION".into();
    response["costs"]["chainFeeCompleteness"] = "LOCAL_EVM_ONLY".into();
    response["costs"]
        .as_object_mut()
        .unwrap()
        .remove("arbitrumFeeUnavailable");
    let proof = evidence(
        response,
        &anchor,
        "test-config",
        l1,
        &Amount(1u8.into()),
        &Amount(20u8.into()),
    )
    .unwrap();
    attach(response, proof);
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};

    fn sample() -> Value {
        let mut response = json!({"transaction":{"from":format!("0x{}", "11".repeat(20))},
                "bindingHash":"binding","verification":{"success":true},
                "costs":{"bindingHash":"binding","balanceReconciliation":{"status":"MATCHED"},"payerNetNativeDebit":"3"}});
        attach_test_estimate(&mut response, 10);
        response
    }

    #[test]
    fn estimate_is_bound_to_the_actual_call_and_anchor() {
        let response = sample();
        assert_eq!(audited_debit(&response).unwrap(), Some(Amount(13u8.into())));
        for (field, value) in [
            ("/transaction/from", json!(format!("0x{}", "55".repeat(20)))),
            ("/transaction/to", json!(format!("0x{}", "66".repeat(20)))),
            ("/transaction/data", json!("0x12345679")),
            ("/transaction/value", json!("1")),
            ("/transactionContext/gas_limit", json!(100000)),
            ("/transactionContext/chain_id", json!(1)),
            ("/costs/arbitrumFeeEstimate/anchor/block_number", json!(101)),
            ("/costs/arbitrumFeeEstimate/configHash", json!("other")),
            ("/costs/arbitrumFeeEstimate/baseFee", json!("2")),
            ("/costs/estimatedPayerNetNativeDebit", json!("14")),
            ("/costs/l1DataNative", json!("9")),
            ("/costs/scope", json!("DECLARED_LOCAL_WRAP_AND_SWAP")),
        ] {
            let mut bad = response.clone();
            *bad.pointer_mut(field).unwrap() = value;
            assert!(audited_debit(&bad).is_err(), "{field}");
        }
        for invalid in [
            "0x".into(),
            format!("0x{}", "ff".repeat(96)),
            format!("0x{}", "00".repeat(97)),
        ] {
            assert!(decode(&json!(invalid)).is_err());
        }
    }

    #[tokio::test]
    async fn node_interface_is_pinned_and_rejects_mismatched_headers() {
        let anchor = test_anchor();
        let mut initial = sample();
        initial["costs"] = json!({"scope":"DECLARED_LOCAL_EVM_TRANSACTION",
            "bindingHash":"binding","balanceReconciliation":{"status":"MATCHED"},
            "chainFeeCompleteness":"LOCAL_EVM_ONLY","payerNetNativeDebit":"3"});
        initial["fees"]["chainFeeCompleteness"] = "LOCAL_EVM_ONLY".into();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().route("/",post(move |Json(req): Json<Value>| {
            counter.fetch_add(1,Ordering::SeqCst);
            async move {
            let a=test_anchor();
            let result = match req["method"].as_str().unwrap() {
                "eth_chainId" => json!("0xa4b1"),
                "eth_getBlockByNumber" => {
                    assert_eq!(req["params"],json!(["0x64",false]));
                    json!({"hash":a.block_hash,"number":"0x64","parentHash":a.parent_hash,"timestamp":"0xa","baseFeePerGas":"0x1"})
                },
                "eth_call" => {
                    let p=&req["params"];
                    assert_eq!(p[1],json!({"blockHash":a.block_hash,"requireCanonical":true}));
                    assert_eq!(p[0]["to"],NODE);
                    assert_eq!(p[0]["gas"],"0x30d40");
                    assert_eq!(p[0]["from"],format!("0x{}","11".repeat(20)));
                    let encoded=&p[0]["data"].as_str().unwrap()[10..];
                    assert_eq!(encoded,format!("{}{}{}{}{}12345678{}","00".repeat(12),"22".repeat(20),"00".repeat(32),format!("{:064x}",96),format!("{:064x}",4),"00".repeat(28)));
                    json!(format!("0x{:064x}{:064x}{:064x}",10,1,20))
                },
                _ => panic!("unexpected method"),
            };
            Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
        }}));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut config = xone_config::load(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
            "dex-router",
        )
        .unwrap();
        let chain = &mut config.config.chains[0];
        chain.key = CHAIN.into();
        chain.genesis_hash = anchor.genesis_hash.clone();
        chain.rpc_urls = vec![url.clone()];
        let sim = &mut config.config.simulation;
        sim.backend = "revm-fixture".into();
        sim.state_file = "state.json".into();
        sim.max_state_bytes = 8_388_608;
        sim.max_instructions = 2_000_000;
        sim.max_memory_bytes = 67_108_864;
        sim.concurrency = 2;
        sim.allowed_targets = vec![format!("0x{}", "22".repeat(20))];
        sim.timeout_ms = 5000;
        let deadline = || Instant::now() + Duration::from_secs(10);
        let mut missing = initial.clone();
        apply(&config, &anchor, &mut missing, deadline()).await;
        assert_eq!(
            missing["costs"]["arbitrumFeeUnavailable"],
            "ARBITRUM_FEE_NOT_CONFIGURED"
        );
        assert!(audited_debit(&missing).unwrap().is_none());
        config.config.simulation.arbitrum_fee_rpc_url = Some(url);
        config.config.validate("dex-router").unwrap();
        let mut expired = initial.clone();
        apply(&config, &anchor, &mut expired, Instant::now()).await;
        assert_eq!(
            expired["costs"]["arbitrumFeeUnavailable"],
            "ARBITRUM_FEE_TIMEOUT"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let mut response = initial.clone();
        apply(&config, &anchor, &mut response, deadline()).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(audited_debit(&response).unwrap(), Some(Amount(13u8.into())));
        let mut bad = anchor;
        bad.timestamp += 1;
        apply(&config, &bad, &mut initial, deadline()).await;
        assert!(audited_debit(&initial).unwrap().is_none());
        assert_eq!(
            initial["costs"]["arbitrumFeeUnavailable"],
            "ARBITRUM_FEE_SOURCE_MISMATCH"
        );
        server.abort();
    }
}
