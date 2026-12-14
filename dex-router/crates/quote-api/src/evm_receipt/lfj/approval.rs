//! Reconcile a caller-supplied external ERC-20 authorization, never a swap
//! binding or a quote. Expiry does not prevent checking a historical receipt.
use super::{
    coreth, digest, err, failure, identity, json, proof, quantity_u64, read_execution_request,
    receipt_hex, rpc, simulation_failure, transactions, witness_api, Api, Bucket, Failure,
    HttpError, LfjSingleExecutor, Result, Value, CHAIN, INVALID, MISMATCH,
};
use axum::{
    extract::{Request, State},
    http::HeaderMap,
    Json,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use xone_domain::{protocols::validate_address, singleton::ZERO_ADDRESS, Amount};
use xone_simulation::lfj_settlement::ApprovalCall;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Approval {
    transaction_hash: String,
    owner: String,
    token: String,
    spender: String,
    amount: Amount,
    execution_adapter_version: String,
    #[serde(default)]
    check_witness: bool,
    #[serde(default)]
    check_finality: bool,
    #[serde(default)]
    check_token_proof: bool,
    #[serde(default)]
    check_pending: bool,
}

pub(crate) async fn approval_receipt(
    State(api): State<Api>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    if !api.admit(&headers, Bucket::Simulation)?.is_admin() {
        return Err(failure(err("TENANT_POLICY_DENIED")));
    }
    let request: Approval = read_execution_request(&api, request, deadline, INVALID).await?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    tokio::time::timeout_at(deadline.into(), observe(&api, &request))
        .await
        .map_err(|_| {
            simulation_failure(Failure::new("SIMULATION_TIMEOUT", "lfj_approval_receipt"))
        })?
        .map(Json)
        .map_err(failure)
}

async fn observe(api: &Api, r: &Approval) -> Result<Value> {
    let config = &api.config.config;
    let mixed = match r.execution_adapter_version.as_str() {
        "xone-lfj-single/1" => false,
        "xone-lfj-v3/1" => true,
        _ => return Err(err(INVALID)),
    };
    if !r
        .transaction_hash
        .strip_prefix("0x")
        .is_some_and(|s| digest(s) && s.bytes().any(|b| b != b'0'))
        || [&r.owner, &r.spender]
            .iter()
            .any(|s| validate_address(s).is_err() || s.as_str() == ZERO_ADDRESS)
        || r.owner == r.spender
        || r.token == r.owner
        || r.token == r.spender
        || !proof::approval_token(&r.token, mixed)
        || r.amount.0.bits() > 128
    {
        return Err(err(INVALID));
    }
    let executors = if mixed {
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
    if executor.target != r.spender {
        return Err(err("LFJ_RECEIPT_BINDING_MISMATCH"));
    }
    let chain = config
        .chains
        .iter()
        .find(|c| c.key == CHAIN && c.rpc_urls.len() == 1)
        .ok_or_else(|| err("PREPARATION_RPC_NOT_CONFIGURED"))?;
    if !r.check_witness && !r.check_finality {
        return query(api, r, executor, &chain.genesis_hash).await;
    }
    let witness = witness_api(api, &chain.rpc_urls[0])?;
    let (primary, secondary) = tokio::try_join!(
        query(api, r, executor, &chain.genesis_hash),
        query(&witness, r, executor, &chain.genesis_hash)
    )?;
    super::agree(api, &witness, primary, secondary, r.check_finality, None).await
}

async fn query(
    api: &Api,
    r: &Approval,
    executor: &LfjSingleExecutor,
    genesis: &str,
) -> Result<Value> {
    identity(api, genesis).await?;
    let receipt = rpc(
        api,
        CHAIN,
        "eth_getTransactionReceipt",
        json!([r.transaction_hash]),
    )
    .await?;
    let mut result = json!({
        "chainKey":CHAIN,"genesisHash":genesis,"transactionHash":r.transaction_hash,
        "owner":r.owner,"token":r.token,"spender":r.spender,"amount":r.amount,
        "executionAdapterVersion":r.execution_adapter_version,
        "authority":"NODE_OBSERVATION","verified":false,"finalized":false,"broadcast":false,"submitted":false,
        "status":"NOT_OBSERVED","settlement":null,"blockHash":receipt["blockHash"],
        "blockNumber":receipt["blockNumber"],"transactionIndex":receipt["transactionIndex"]
    });
    let call = ApprovalCall::new(&r.owner, &r.token, &r.spender, &r.amount)?;
    if r.check_pending {
        result["pending"] = Value::Null;
    }
    if receipt.is_null() {
        if r.check_finality || r.check_token_proof {
            return Err(err(MISMATCH));
        }
        if r.check_pending {
            let hash = &r.transaction_hash;
            result["pending"] =
                transactions::pending_call(api, CHAIN, hash, &json!(call.transaction()), |wire| {
                    call.pending(hash, wire)
                })
                .await?;
            if !result["pending"].is_null() {
                result["status"] = json!("PENDING");
            }
        }
        return Ok(result);
    }
    if receipt["transactionHash"] != r.transaction_hash
        || receipt["type"] != "0x2"
        || receipt["from"] != r.owner
        || receipt["to"] != r.token
        || quantity_u64(&receipt["blockNumber"])? == 0
    {
        return Err(err(MISMATCH));
    }
    let mut proof = coreth::prove(api, &receipt).await?;
    let (success, mut settlement) = call
        .included(&proof.block, &receipt, &proof.wire, r.check_pending)
        .map_err(|_| err(MISMATCH))?;
    let code = rpc(
        api,
        CHAIN,
        "eth_getCode",
        json!([r.spender,{"blockHash":receipt["blockHash"],"requireCanonical":true}]),
    )
    .await?;
    let bytes = hex::decode(receipt_hex(&code)?).map_err(|_| err(MISMATCH))?;
    if bytes.is_empty() || hex::encode(Sha256::digest(&bytes)) != executor.code_sha256 {
        return Err(err(MISMATCH));
    }
    let (after, evidence) = proof::approval(
        api,
        &proof,
        &r.token,
        &r.owner,
        &r.spender,
        r.check_token_proof,
    )
    .await?;
    if success
        && proof.block["transactions"]
            .as_array()
            .and_then(|xs| xs.last())
            == Some(&receipt["transactionHash"])
        && after != r.amount.to_string()
    {
        return Err(err(MISMATCH));
    }
    if let Some(evidence) = evidence {
        result["tokenProof"] = evidence;
    }
    proof.recheck(api).await?;
    settlement["allowanceAfter"] = json!(after);
    result["settlement"] = settlement;
    result["receiptCommitment"] = proof.commitment;
    result["status"] = json!(if success { "SUCCESS" } else { "REVERTED" });
    Ok(result)
}
