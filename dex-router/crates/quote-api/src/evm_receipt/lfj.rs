//! Observe an externally submitted Avalanche swap. Optional journal recovery
//! restores the binding, never a cached answer or a finality claim.
use super::{
    base_split::{binding_digest, binding_value, digest},
    err, json, quantity, quantity_u64, receipt_hex, rpc, Api, Result, Value,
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
use xone_simulation::lfj_settlement::{
    reconcile_pending, reconcile_receipt, validate_receipt_binding,
};

mod balances;
mod coreth;
mod proof;
const CHAIN: &str = "evm:43114";
const INVALID: &str = "INVALID_RECEIPT_REQUEST";
const MISMATCH: &str = "EVM_NODE_RECEIPT_MISMATCH";

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptRequest {
    transaction_hash: String,
    #[serde(default, deserialize_with = "binding_value")]
    binding: Value,
    #[serde(default, deserialize_with = "binding_digest")]
    binding_hash: Option<String>,
    #[serde(default)]
    persist: bool,
    #[serde(default)]
    check_balances: bool,
    #[serde(default)]
    check_witness: bool,
    #[serde(default)]
    check_finality: bool,
    #[serde(default)]
    check_state_proof: bool,
    #[serde(default)]
    check_token_proof: bool,
    #[serde(default)]
    check_pending: bool,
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
        || match &request.binding_hash {
            Some(id) => !request.persist || !request.binding.is_null() || !digest(id),
            None => request.binding.is_null(),
        }
    {
        return Err(failure(err(INVALID)));
    }
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    tokio::time::timeout_at(deadline.into(), observe(&api, request, deadline))
        .await
        .map_err(|_| simulation_failure(Failure::new("SIMULATION_TIMEOUT", "lfj_receipt")))?
        .map(Json)
        .map_err(failure)
}

async fn observe(api: &Api, mut request: ReceiptRequest, deadline: Instant) -> Result<Value> {
    request.check_witness |= request.check_finality;
    request.check_state_proof |= request.check_token_proof;
    request.check_balances |= request.check_state_proof;
    if !request.persist {
        return query_nodes(api, &request, None).await;
    }
    let journal = api
        .receipts
        .as_ref()
        .ok_or_else(|| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
    let id = request
        .binding_hash
        .as_deref()
        .or_else(|| request.binding["binding_hash"].as_str())
        .filter(|id| digest(id))
        .ok_or_else(|| err("LFJ_RECEIPT_BINDING_MISMATCH"))?;
    let previous = journal
        .lock()
        .map_err(|_| err("RECEIPT_LOCK"))?
        .lfj_external_load(&request.transaction_hash, id)?;
    let recovered = request.binding_hash.is_some();
    let pinned = previous.as_ref().and_then(|old| old.finality.clone());
    let revision = if let Some(old) = previous {
        if !api
            .config
            .config
            .chains
            .iter()
            .any(|c| c.key == CHAIN && c.genesis_hash == old.genesis_hash)
        {
            return Err(err("EVM_RPC_WRONG_GENESIS"));
        }
        if recovered {
            request.binding = old.binding;
        } else if request.binding != old.binding {
            return Err(err("LFJ_RECEIPT_BINDING_MISMATCH"));
        }
        request.check_balances |= old.check_balances;
        request.check_witness |= old.check_witness;
        request.check_state_proof |= old.check_state_proof;
        request.check_token_proof |= old.check_token_proof;
        request.check_pending |= old.check_pending;
        request.check_finality |= old.finality.is_some();
        old.revision
    } else if recovered {
        return Err(err("RECEIPT_NOT_FOUND"));
    } else {
        0
    };
    // Never hold the file lock's mutex across the RPC calls. A concurrent
    // refresh must still match our revision when we commit the observation.
    let mut result = query_nodes(api, &request, pinned.as_ref()).await?;
    let mut journal = journal.lock().map_err(|_| err("RECEIPT_LOCK"))?;
    if Instant::now() >= deadline {
        return Err(err("SIMULATION_TIMEOUT"));
    }
    let saved =
        journal.lfj_external_record(&request.binding, &result, request.check_balances, revision)?;
    result["journal"] = json!({"revision":saved.revision,"reorganizations":saved.reorganizations,
        "checkFinality":saved.finality.is_some(),"checkStateProof":saved.check_state_proof,
        "checkTokenProof":saved.check_token_proof,"checkPending":saved.check_pending,
        "checkBalances":saved.check_balances,"checkWitness":saved.check_witness,"recovered":recovered});
    Ok(result)
}

async fn query_nodes(
    api: &Api,
    request: &ReceiptRequest,
    pinned: Option<&(u64, String)>,
) -> Result<Value> {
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
    if request.check_finality {
        primary["finality"] =
            coreth::finality(api, &witness, &primary["receiptCommitment"], pinned).await?;
    }
    Ok(primary)
}

// A node can lose the transaction or mine it between reads. Authenticate the
// envelope independently, then reject a receipt that appeared during lookup.
async fn pending(api: &Api, request: &ReceiptRequest) -> Result<Value> {
    let hash = &request.transaction_hash;
    let tx = rpc(api, CHAIN, "eth_getTransactionByHash", json!([hash])).await?;
    let mut summary = Value::Null;
    if !tx.is_null() {
        let call = &request.binding["transaction"];
        if tx["hash"] != *hash
            || tx["type"] != "0x2"
            || tx["chainId"] != "0xa86a"
            || tx["from"] != call["from"]
            || tx["to"] != call["to"]
            || tx["input"] != call["data"]
            || tx["value"] != "0x0"
            || tx.get("accessList").is_some_and(|v| v != &json!([]))
            || ["blockHash", "blockNumber", "transactionIndex"]
                .iter()
                .any(|key| tx.get(*key) != Some(&Value::Null))
        {
            return Err(err(MISMATCH));
        }
        let raw = rpc(api, CHAIN, "eth_getRawTransactionByHash", json!([hash])).await?;
        summary = reconcile_pending(
            hash,
            raw.as_str().ok_or_else(|| err(MISMATCH))?,
            &request.binding,
        )
        .map_err(|_| err(MISMATCH))?;
        for (field, signed) in [
            ("nonce", "nonce"),
            ("gas", "gasLimit"),
            ("maxFeePerGas", "maxFeePerGas"),
            ("maxPriorityFeePerGas", "maxPriorityFeePerGas"),
        ] {
            if summary[signed] != quantity(&tx[field]).map_err(|_| err(MISMATCH))?.to_string() {
                return Err(err(MISMATCH));
            }
        }
    }
    if !rpc(api, CHAIN, "eth_getTransactionReceipt", json!([hash]))
        .await?
        .is_null()
    {
        return Err(err(MISMATCH));
    }
    Ok(summary)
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
    if request.check_pending {
        result["pending"] = Value::Null;
    }
    if receipt.is_null() {
        if request.check_state_proof || request.check_finality {
            return Err(err(MISMATCH));
        }
        if request.check_pending {
            result["pending"] = pending(api, request).await?;
            if !result["pending"].is_null() {
                result["status"] = json!("PENDING");
            }
        }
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
    let mut settlement = reconcile_receipt(&proof.block, &receipt, &proof.wire, &request.binding)
        .map_err(|_| err(MISMATCH))?;
    if request.check_balances {
        settlement["balances"] =
            balances::check(api, &proof.block, &receipt, &request.binding, &settlement).await?;
        result["balancesVerified"] = json!(true);
    }
    if request.check_state_proof {
        result["stateProof"] =
            proof::check(api, &proof, &receipt, &bytes, &settlement["balances"]).await?;
    }
    if request.check_token_proof {
        result["tokenProof"] = proof::tokens(api, &proof, &settlement["balances"]).await?;
    }
    proof.recheck(api).await?;
    result["status"] = settlement["status"].clone();
    result["settlement"] = settlement;
    result["receiptCommitment"] = proof.commitment;
    Ok(result)
}
