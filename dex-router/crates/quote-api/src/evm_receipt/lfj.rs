//! Observe an externally submitted Avalanche swap. No signing, submission,
//! storage or finality claim. The caller supplies the execution binding.
use super::{
    base_split::{binding_value, digest},
    err, json, quantity_u64, receipt_hex, rpc, Api, Result, Value,
};
use crate::{
    failure, local_simulation::Failure, read_execution_request, simulation_failure, Bucket,
    HttpError,
};
use axum::{
    extract::{Request, State},
    http::HeaderMap,
    Json,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use xone_config::LfjSingleExecutor;
use xone_simulation::lfj_settlement::{reconcile_receipt, validate_receipt_binding};

mod coreth;
const CHAIN: &str = "evm:43114";
const INVALID: &str = "INVALID_RECEIPT_REQUEST";
const MISMATCH: &str = "EVM_NODE_RECEIPT_MISMATCH";

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptRequest {
    transaction_hash: String,
    #[serde(deserialize_with = "binding_value")]
    binding: Value,
    #[serde(default)]
    check_witness: bool,
}

pub(crate) async fn receipt(
    State(api): State<Api>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    if !api.admit(&headers, Bucket::Simulation)?.is_admin() {
        return Err(failure(err("TENANT_POLICY_DENIED")));
    }
    let request: ReceiptRequest = read_execution_request(&api, request, deadline, INVALID).await?;
    if !request
        .transaction_hash
        .strip_prefix("0x")
        .is_some_and(digest)
    {
        return Err(failure(err(INVALID)));
    }
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    tokio::time::timeout_at(deadline.into(), observe(&api, &request))
        .await
        .map_err(|_| simulation_failure(Failure::new("SIMULATION_TIMEOUT", "lfj_receipt")))?
        .map(Json)
        .map_err(failure)
}

async fn observe(api: &Api, request: &ReceiptRequest) -> Result<Value> {
    let config = &api.config.config;
    let binding = &request.binding;
    let executors = if binding.get("lfj_first").is_some() {
        &config.api.lfj_v3_execution
    } else {
        &config.api.lfj_single_execution
    };
    let executor = executors
        .get(CHAIN)
        .filter(|e| {
            config
                .simulation
                .evm_allowed_targets(CHAIN)
                .contains(&e.target)
        })
        .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
    executor.validate()?;
    if binding["executor"] != json!(executor) || validate_receipt_binding(binding).is_err() {
        return Err(err("LFJ_RECEIPT_BINDING_MISMATCH"));
    }
    let chain = config
        .chains
        .iter()
        .find(|c| c.key == CHAIN && c.rpc_urls.len() == 1)
        .ok_or_else(|| err("PREPARATION_RPC_NOT_CONFIGURED"))?;
    if !request.check_witness {
        return query(api, request, executor, &chain.genesis_hash).await;
    }
    let url = &config.api.lfj_receipt_witness_rpc;
    xone_config::validate_lfj_receipt_witness(&chain.rpc_urls[0], url)?;
    let mut witness = api.clone();
    Arc::make_mut(&mut witness.config)
        .config
        .chains
        .iter_mut()
        .find(|c| c.key == CHAIN)
        .ok_or_else(|| err("LFJ_RECEIPT_WITNESS_CONFIG"))?
        .rpc_urls = vec![url.clone()];
    let (mut primary, secondary) = tokio::try_join!(
        query(api, request, executor, &chain.genesis_hash),
        query(&witness, request, executor, &chain.genesis_hash)
    )?;
    if primary != secondary {
        return Err(err("EVM_NODE_RECEIPT_WITNESS_MISMATCH"));
    }
    primary["witness"] = json!({"sources":2,"matched":true});
    Ok(primary)
}

async fn query(
    api: &Api,
    request: &ReceiptRequest,
    executor: &LfjSingleExecutor,
    genesis_hash: &str,
) -> Result<Value> {
    if quantity_u64(&rpc(api, CHAIN, "eth_chainId", json!([])).await?)? != 43114 {
        return Err(err("EVM_RPC_WRONG_CHAIN"));
    }
    let genesis = rpc(api, CHAIN, "eth_getBlockByNumber", json!(["0x0", false])).await?;
    if genesis["number"] != "0x0"
        || genesis["hash"] != genesis_hash
        || !genesis_hash
            .strip_prefix("0x")
            .is_some_and(|s| digest(s) && s.bytes().any(|b| b != b'0'))
    {
        return Err(err("EVM_RPC_WRONG_GENESIS"));
    }
    let tx = &request.transaction_hash;
    let receipt = rpc(api, CHAIN, "eth_getTransactionReceipt", json!([tx])).await?;
    let mut result = json!({
        "chainKey":CHAIN,"genesisHash":genesis_hash,"transactionHash":tx,
        "bindingHash":request.binding["binding_hash"],"authority":"NODE_OBSERVATION",
        "bindingSource":"CALLER_SUPPLIED","quoteVerified":false,"finalized":false,
        "submitted":false,"broadcast":false,"verified":false,"balancesVerified":false,
        "blockHash":receipt["blockHash"],"blockNumber":receipt["blockNumber"],
        "transactionIndex":receipt["transactionIndex"],"status":"NOT_OBSERVED","settlement":null,
    });
    if receipt.is_null() {
        return Ok(result);
    }
    if receipt["transactionHash"] != *tx
        || receipt["type"] != "0x2"
        || receipt["from"] != request.binding["transaction"]["from"]
        || receipt["to"] != executor.target
        || receipt.get("contractAddress") != Some(&Value::Null)
        || quantity_u64(&receipt["blockNumber"])? == 0
    {
        return Err(err(MISMATCH));
    }
    let mut proof = coreth::prove(api, &receipt).await?;
    // Code is a canonical RPC observation at execution height. No claim of a
    // state proof from this header, especially with deferred SAE commitments.
    let code = rpc(
        api,
        CHAIN,
        "eth_getCode",
        json!([executor.target,{"blockHash":receipt["blockHash"],"requireCanonical":true}]),
    )
    .await?;
    let bytes = hex::decode(receipt_hex(&code)?).map_err(|_| err(MISMATCH))?;
    if bytes.is_empty() || hex::encode(Sha256::digest(&bytes)) != executor.code_sha256 {
        return Err(err(MISMATCH));
    }
    let settlement = reconcile_receipt(&proof.block, &receipt, &proof.wire, &request.binding)
        .map_err(|_| err(MISMATCH))?;
    proof.recheck(api).await?;
    result["status"] = settlement["status"].clone();
    result["settlement"] = settlement;
    result["receiptCommitment"] = proof.commitment;
    Ok(result)
}
