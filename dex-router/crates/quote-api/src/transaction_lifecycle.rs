//! Explicit opt-in wallet submission, signed preflight and durable receipt updates.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use execution_receipts::{Journal, Receipt, State as TransactionState};
use sha2::{Digest, Sha256};
use xone_execution_plan::solana_signed::{verify, SignedTransaction};

mod block_review;
mod settlement_chain;
pub(crate) mod tracked;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SubmissionRequest {
    signed_transaction: String,
    evidence_hash: String,
    #[serde(default)]
    confirm: bool,
}
fn decode(value: &str) -> Result<Vec<u8>> {
    if value.len() > 1644 {
        return Err(err("SIGNED_TRANSACTION_INVALID"));
    }
    STANDARD
        .decode(value)
        .map_err(|_| err("SIGNED_TRANSACTION_INVALID"))
}
fn journal(api: &Api) -> Result<&Arc<Mutex<Journal>>> {
    api.receipts
        .as_ref()
        .ok_or_else(|| err("TRANSACTION_SUBMISSION_DISABLED"))
}
fn policy(api: &Api, chain: &str) -> Result<()> {
    let c = &api.config.config.api;
    if !c.transaction_submission_enabled
        || !c.transaction_submission_chains.iter().any(|v| v == chain)
    {
        return Err(err("TRANSACTION_SUBMISSION_DISABLED"));
    }
    Ok(())
}
fn rpc_endpoint<'a>(api: &'a Api, chain: &str, preparation: Option<&Value>) -> Result<&'a str> {
    let configured = api
        .config
        .config
        .chains
        .iter()
        .find(|v| v.key == chain)
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    if let Some(selection) = preparation.and_then(|value| value.get("rpcSourceSelection")) {
        let fingerprint = selection["selectedSourceFingerprint"]
            .as_str()
            .filter(|_| selection["policy"] == "ONE_ENDPOINT_PER_ATTEMPT")
            .ok_or_else(|| err("PREPARATION_RPC_SOURCE_INVALID"))?;
        return configured
            .rpc_urls
            .iter()
            .find(|url| xone_execution_preparation::solana_rpc_fingerprint(url) == fingerprint)
            .map(String::as_str)
            .ok_or_else(|| err("PREPARATION_RPC_SOURCE_CHANGED"));
    }
    configured
        .rpc_urls
        .first()
        .map(String::as_str)
        .ok_or_else(|| err("PREPARATION_RPC_NOT_CONFIGURED"))
}

pub(super) async fn primary_rpc(
    api: &Api,
    chain: &str,
    method: &str,
    params: Value,
) -> Result<Value> {
    primary_rpc_with_budget(api, chain, method, params, None).await
}

async fn rpc(
    api: &Api,
    chain: &str,
    preparation: &Value,
    method: &str,
    params: Value,
) -> Result<Value> {
    rpc_at(
        api,
        rpc_endpoint(api, chain, Some(preparation))?,
        method,
        params,
    )
    .await
}

async fn rpc_at(api: &Api, url: &str, method: &str, params: Value) -> Result<Value> {
    rpc_at_with_budget(api, url, method, params, None).await
}

// Evidence assembled from several RPCs must charge the raw envelope bytes,
// including whitespace, before decoding the responses.
pub(super) async fn primary_rpc_with_budget(
    api: &Api,
    chain: &str,
    method: &str,
    params: Value,
    remaining: Option<&mut usize>,
) -> Result<Value> {
    rpc_at_with_budget(api, rpc_endpoint(api, chain, None)?, method, params, remaining).await
}

async fn rpc_at_with_budget(
    api: &Api,
    url: &str,
    method: &str,
    params: Value,
    remaining: Option<&mut usize>,
) -> Result<Value> {
    let client = quote_metrics::rpc_client(|| rpc_client(api))?;
    read_rpc(&client, url, method, params, remaining).await
}

fn rpc_client(api: &Api) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(
            api.config.config.api.quote_timeout_ms.clamp(1000, 15000),
        ))
        .build()
        .map_err(|_| err("TRANSACTION_RPC_UNAVAILABLE"))
}

async fn read_rpc(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    params: Value,
    remaining: Option<&mut usize>,
) -> Result<Value> {
    let attempt = xone_execution_preparation::rpc_meter::start(method, &params);
    let result = read_rpc_inner(client, url, method, params, remaining).await;
    if let Some(attempt) = attempt {
        attempt.finish(result.as_ref().ok());
    }
    result
}

async fn read_rpc_inner(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    params: Value,
    mut remaining: Option<&mut usize>,
) -> Result<Value> {
    let mut response = client
        .post(url)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
        .send()
        .await
        .map_err(|_| err("TRANSACTION_RPC_UNAVAILABLE"))?;
    if !response.status().is_success() {
        return Err(err("TRANSACTION_RPC_UNAVAILABLE"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| err("TRANSACTION_RPC_UNAVAILABLE"))?
    {
        if bytes.len() + chunk.len() > 8 * 1024 * 1024 {
            return Err(err("TRANSACTION_RPC_LIMIT"));
        }
        if let Some(left) = remaining.as_deref_mut() {
            *left = left.checked_sub(chunk.len()).ok_or_else(|| {
                if matches!(method, "getGenesisHash" | "getBlock") {
                    err("TRANSACTION_RPC_LIMIT")
                } else {
                    err("EVM_RPC_RESPONSE_BUDGET")
                }
            })?;
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| err("TRANSACTION_RPC_INVALID"))?;
    if value["jsonrpc"] != "2.0" || value["id"] != 1 {
        return Err(err("TRANSACTION_RPC_INVALID"));
    }
    if let Some(error) = value.get("error") {
        if method == "getBlock"
            && params[1]["transactionDetails"] == "none"
            && value.get("result").is_none()
            && matches!(
                error["code"].as_i64(),
                Some(-32001 | -32004 | -32007 | -32009 | -32014)
            )
        {
            return Err(err("PREPARATION_BLOCK_UNAVAILABLE"));
        }
        return Err(err("TRANSACTION_RPC_INVALID"));
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))
}
pub(super) async fn genesis(
    api: &Api,
    chain: &str,
    preparation: &Value,
    expected: &str,
) -> Result<()> {
    genesis_at(api, rpc_endpoint(api, chain, Some(preparation))?, expected).await
}
async fn genesis_at(api: &Api, url: &str, expected: &str) -> Result<()> {
    if rpc_at(api, url, "getGenesisHash", json!([]))
        .await?
        .as_str()
        != Some(expected)
    {
        return Err(err("PREPARATION_WRONG_CHAIN"));
    }
    Ok(())
}
fn signed(
    api: &Api,
    id: &str,
    preparation: &str,
    request: &SubmissionRequest,
) -> Result<(solana_simulation::Prepared, SignedTransaction, Vec<u8>)> {
    let p = solana_simulation::selected(api, id, preparation)?;
    policy(api, &p.context.chain_key)?;
    for pool in std::iter::once(&p.pool).chain(&p.route) {
        if !xone_protocol_math::capabilities::describe(pool)?.wallet_submission {
            return Err(err("TRANSACTION_SUBMISSION_DISABLED"));
        }
    }
    let engine = api
        .solana_sbf
        .as_ref()
        .ok_or_else(|| err("INDEPENDENT_SIMULATION_REQUIRED"))?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == p.context.chain_key)
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    if !engine.available_for_allocation(&p.pool, &p.route, &chain.genesis_hash) {
        return Err(err("SBF_BANK_NOT_COVERED"));
    }
    let evidence = p
        .evidence
        .as_ref()
        .ok_or_else(|| err("INDEPENDENT_SIMULATION_REQUIRED"))?;
    if evidence["success"] != true
        || evidence["evidenceHash"].as_str() != Some(request.evidence_hash.as_str())
        || evidence["preparationHash"] != p.result["preparationHash"]
        || (!p.route.is_empty()
            && (evidence["routeLegs"] != p.result["routeLegs"]
                || evidence["routePathEnds"] != p.result["routePathEnds"]
                || evidence["routeAtaCreations"] != p.result["routeAtaCreations"]
                || evidence["routeIntermediateBalancesReconciled"] != true))
    {
        return Err(err("INDEPENDENT_SIMULATION_REQUIRED"));
    }
    let raw = decode(&request.signed_transaction)?;
    let unsigned = decode(
        p.result["unsignedTransaction"]
            .as_str()
            .ok_or_else(|| err("SIGNED_TRANSACTION_INVALID"))?,
    )?;
    let info = verify(&unsigned, &raw, &p.context.caller)?;
    Ok((p, info, raw))
}
pub(crate) async fn verify_wallet(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((id, preparation)): Path<(String, String)>,
    Json(request): Json<SubmissionRequest>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    let (p, info, _) = signed(&api, &id, &preparation, &request).map_err(failure)?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    solana_simulation::check_current_policy(&api, &p)
        .await
        .map_err(failure)?;
    Ok(Json(
        json!({"signature":info.signature,"transactionSha256":info.transaction_sha256,"messageSha256":info.message_sha256,"preparationHash":preparation,"evidenceHash":request.evidence_hash,"signed":true,"submitted":false}),
    ))
}
struct Preflight {
    minimum_send_slot: u64,
    witness: Value,
}
pub(super) fn minimum_preflight_slot(prepared: &Value) -> Result<u64> {
    let observed = prepared["observedSlot"]
        .as_u64()
        .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
    if prepared.get("costs").is_none() {
        return Ok(observed);
    }
    let blockhash_slot = match prepared.get("blockhashObservedSlot") {
        Some(value) => value
            .as_u64()
            .filter(|slot| *slot >= observed)
            .ok_or_else(|| err("TRANSACTION_FEE_CONTEXT_INVALID"))?,
        None => observed,
    };
    let cost = &prepared["costs"];
    if cost["modelVersion"] != "xone-solana-native-cost/1"
        || cost["status"] != "MESSAGE_BOUND_RPC_ESTIMATE"
        || cost["feeMinimumContextSlot"] != blockhash_slot
        || cost["accountObservedSlot"] != observed
        || cost["networkFeeNative"] != prepared["feeLamports"]
    {
        return Err(err("TRANSACTION_FEE_CONTEXT_INVALID"));
    }
    let fee = cost["feeObservedSlot"]
        .as_u64()
        .filter(|n| *n >= blockhash_slot)
        .ok_or_else(|| err("TRANSACTION_FEE_CONTEXT_INVALID"))?;
    Ok(fee)
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct BlockhashObservation<'a> {
    authority: &'static str,
    recent_blockhash: &'a str,
    minimum_context_slot: u64,
    observed_slot: u64,
    block_height: u64,
    last_valid_block_height: u64,
}

pub(super) async fn observe_blockhash<'a>(
    api: &Api,
    p: &'a solana_simulation::Prepared,
) -> Result<BlockhashObservation<'a>> {
    observe_blockhash_at(api, p, minimum_preflight_slot(&p.result)?, 0).await
}

async fn observe_blockhash_at<'a>(
    api: &Api,
    p: &'a solana_simulation::Prepared,
    slot: u64,
    minimum_height: u64,
) -> Result<BlockhashObservation<'a>> {
    let chain = &p.context.chain_key;
    let last = p.result["lastValidBlockHeight"]
        .as_u64()
        .ok_or_else(|| err("PREPARATION_BLOCKHASH_EXPIRED"))?;
    let height = rpc(
        api,
        chain,
        &p.result,
        "getBlockHeight",
        json!([{"commitment":"confirmed","minContextSlot":slot}]),
    )
    .await?
    .as_u64()
    .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
    if height < minimum_height {
        return Err(err("PREPARATION_STALE_RPC"));
    }
    if height > last {
        return Err(err("PREPARATION_BLOCKHASH_EXPIRED"));
    }
    let blockhash = p.result["recentBlockhash"]
        .as_str()
        .ok_or_else(|| err("PREPARATION_BLOCKHASH_EXPIRED"))?;
    let valid = rpc(
        api,
        chain,
        &p.result,
        "isBlockhashValid",
        json!([blockhash,{"commitment":"confirmed","minContextSlot":slot}]),
    )
    .await?;
    let observed = valid["context"]["slot"]
        .as_u64()
        .filter(|value| *value >= slot)
        .ok_or_else(|| err("PREPARATION_STALE_RPC"))?;
    if valid["value"] != true {
        return Err(err("PREPARATION_BLOCKHASH_EXPIRED"));
    }
    Ok(BlockhashObservation {
        authority: "CONFIRMED_RPC_OBSERVATION",
        recent_blockhash: blockhash,
        minimum_context_slot: slot,
        observed_slot: observed,
        block_height: height,
        last_valid_block_height: last,
    })
}

async fn preflight(
    api: &Api,
    p: &solana_simulation::Prepared,
    raw: &[u8],
    expected_genesis: &str,
) -> Result<Preflight> {
    let message = raw
        .get(65..)
        .ok_or_else(|| err("SIGNED_TRANSACTION_INVALID"))?;
    if STANDARD.encode(message) != p.result["messageBase64"] {
        return Err(err("SIGNED_TRANSACTION_INVALID"));
    }
    let message_sha256 = format!("{:x}", Sha256::digest(message));
    let chain = &p.context.chain_key;
    let review = block_review::verify(api, p, expected_genesis).await?;
    let blockhash = observe_blockhash(api, p).await?;
    let observed_blockhash_slot = blockhash.observed_slot;
    let fee = rpc(
        api,
        chain,
        &p.result,
        "getFeeForMessage",
        json!([p.result["messageBase64"],{"commitment":"confirmed","minContextSlot":observed_blockhash_slot}]),
    )
    .await?;
    let cost = fee["value"]
        .as_u64()
        .ok_or_else(|| err("PREPARATION_BLOCKHASH_EXPIRED"))?;
    let fee_slot = fee["context"]["slot"]
        .as_u64()
        .filter(|n| *n >= observed_blockhash_slot)
        .ok_or_else(|| err("PREPARATION_STALE_RPC"))?;
    if p.result["feeLamports"].as_str() != Some(cost.to_string().as_str()) {
        return Err(err("PREPARATION_FEE_CHANGED"));
    }
    let mut addresses = vec![
        p.result["sourceTokenAccount"].clone(),
        p.result["destinationTokenAccount"].clone(),
        json!(p.context.caller),
    ];
    addresses.extend(
        xone_execution_preparation::solana_intermediate_accounts(&p.result)?
            .into_iter()
            .map(|key| json!(key.address)),
    );
    let before = rpc(
        api,
        chain,
        &p.result,
        "getMultipleAccounts",
        json!([addresses,{"encoding":"base64","commitment":"confirmed","minContextSlot":fee_slot}]),
    )
    .await?;
    let observed = before["context"]["slot"]
        .as_u64()
        .filter(|n| *n >= fee_slot)
        .ok_or_else(|| err("PREPARATION_STALE_RPC"))?;
    solana_simulation::check_current_policy(api, p).await?;
    let simulation=rpc(api,chain,&p.result,"simulateTransaction",json!([STANDARD.encode(raw),{"encoding":"base64","commitment":"confirmed","minContextSlot":observed,"sigVerify":true,"replaceRecentBlockhash":false,"accounts":{"encoding":"base64","addresses":addresses}}])).await?;
    if simulation["value"].get("err") != Some(&Value::Null) {
        return Err(err("PREPARATION_SIMULATION_FAILED"));
    }
    let simulated_slot = simulation["context"]["slot"]
        .as_u64()
        .filter(|n| *n >= observed)
        .ok_or_else(|| err("PREPARATION_STALE_RPC"))?;
    let before = before["value"]
        .as_array()
        .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
    let after = simulation["value"]["accounts"]
        .as_array()
        .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
    xone_execution_preparation::verify_simulated_settlement(
        &p.context, &p.result, before, after, cost,
    )?;
    // The fee and signed simulation can span several slots. The earlier
    // blockhash observation cannot authorize a send at the later slot.
    let final_validity =
        observe_blockhash_at(api, p, simulated_slot, blockhash.block_height).await?;
    Ok(Preflight {
        minimum_send_slot: final_validity.observed_slot,
        witness: json!({"modelVersion":"xone-solana-fee-preflight/2","sourceAuthority":"SUBMISSION_RPC_OBSERVATION","sameBankClaimed":false,"historicalBankVerified":false,"independentProductionVerification":false,
            "feeMessageSha256":message_sha256,"transactionSha256":format!("{:x}",Sha256::digest(raw)),"preparationHash":p.result["preparationHash"],"chainKey":chain,"genesisHash":expected_genesis,"feeCommitment":"confirmed","feeResultHashEncoding":"CANONICAL_DECODED_RESULT_SHA256","networkFeeNative":cost.to_string(),"nativeUnit":"LAMPORTS",
            "finalizedBlockReview":review,"preparationMinimumContextSlot":blockhash.minimum_context_slot,"blockhashValidity":blockhash,"feeObservedSlot":fee_slot,"accountObservedSlot":observed,"simulationObservedSlot":simulated_slot,
            "minimumSendContextSlot":final_validity.observed_slot,"finalBlockhashValidity":final_validity,"observedAtMs":now_ms(),"feeResultHash":hash(&fee)?}),
    })
}

pub(crate) async fn submit(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((id, preparation)): Path<(String, String)>,
    Json(request): Json<SubmissionRequest>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    if !request.confirm {
        return Err(failure(err("TRANSACTION_CONFIRMATION_REQUIRED")));
    }
    let raw = decode(&request.signed_transaction).map_err(failure)?;
    if raw.len() < 65 {
        return Err(failure(err("SIGNED_TRANSACTION_INVALID")));
    }
    let signature = bs58::encode(&raw[1..65]).into_string();
    use execution_receipts::submission::{admit, Admission};
    let existing = match admit(
        journal(&api).map_err(failure)?,
        &api.permits,
        signature,
        &id,
        &preparation,
        &request.evidence_hash,
        &raw,
    )
    .map_err(failure)?
    {
        Admission::Stored(existing) => existing,
        Admission::Wait(mut replies) => {
            return replies
                .recv()
                .await
                .map_err(|_| failure(err("TRANSACTION_SUBMISSION_INTERRUPTED")))?
                .map(Json)
                .map_err(failure);
        }
        Admission::Start(leader) => {
            let result = submit_once(&api, id, preparation, request).await;
            return leader.finish(result).map(Json).map_err(failure);
        }
    };
    if existing.quote_id != id || existing.preparation["preparationHash"] != preparation {
        return Err(failure(err("PREPARATION_QUOTE_MISMATCH")));
    }
    if existing.evidence_hash != request.evidence_hash {
        return Err(failure(err("INDEPENDENT_SIMULATION_REQUIRED")));
    }
    verify(
        &decode(
            existing.preparation["unsignedTransaction"]
                .as_str()
                .ok_or_else(|| failure(err("SIGNED_TRANSACTION_INVALID")))?,
        )
        .map_err(failure)?,
        &raw,
        &existing.context.caller,
    )
    .map_err(failure)?;
    Ok(Json(existing.public()))
}

async fn submit_once(
    api: &Api,
    id: String,
    preparation: String,
    request: SubmissionRequest,
) -> Result<Value> {
    let (p, info, raw) = signed(api, &id, &preparation, &request)?;
    solana_simulation::check_current_policy(api, &p).await?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == p.context.chain_key)
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    // Do not give an RPC a broadcastable transaction until the local
    // signed execution has reproduced the exact reviewed settlement.
    let signed_simulation = solana_simulation::signed_replay(
        api,
        &p,
        &chain.genesis_hash,
        &request.signed_transaction,
        &info,
    )
    .await?;
    solana_simulation::check_current_policy(api, &p).await?;
    let mut preflight = preflight(api, &p, &raw, &chain.genesis_hash).await?;
    preflight.witness["signedSimulation"] = signed_simulation;
    solana_simulation::check_current_policy(api, &p).await?;
    let now = now_ms();
    let receipt = Receipt {
        schema_version: 5,
        signature: info.signature.clone(),
        transaction_sha256: info.transaction_sha256,
        signed_transaction: request.signed_transaction,
        context: p.context,
        genesis_hash: chain.genesis_hash.clone(),
        quote_id: id,
        preparation: p.result,
        evidence_hash: request.evidence_hash,
        fee_preflight: Some(preflight.witness),
        local_send_skipped: None,
        failure_fee: None,
        witness: None,
        state: TransactionState::Submitting,
        created_at_ms: now,
        updated_at_ms: now,
        confirmation_status: None,
        slot: None,
        settlement: None,
        error: None,
    };
    let params = json!([STANDARD.encode(raw),{"encoding":"base64","skipPreflight":false,
        "preflightCommitment":"confirmed","maxRetries":0,
        "minContextSlot":preflight.minimum_send_slot}]);
    let prior = receipt.clone();
    let (mut receipt, reserved) = journal(api)?
        .lock()
        .map_err(|_| err("RECEIPT_LOCK"))?
        .reserve_for_send(receipt, || {
            api.check_view(&p.view).is_ok()
                && api
                    .replica
                    .view(&chain.key)
                    .is_ok_and(|live| live.view_id == p.view.view_id)
                && p.view.is_valid()
        })?;
    if !reserved {
        return Ok(receipt.public());
    }
    // A durable SUBMITTING intent precedes this call. An uncertain result is
    // reconciled by signature; never automatically send it again.
    let response = rpc(
        api,
        &receipt.context.chain_key,
        &receipt.preparation,
        "sendTransaction",
        params,
    )
    .await;
    receipt.updated_at_ms = now_ms();
    match response {
        Ok(value) if value.as_str() == Some(receipt.signature.as_str()) => {
            receipt.state = TransactionState::Submitted;
        }
        Ok(_) => {
            receipt.state = TransactionState::Unknown;
            receipt.error = Some(json!({"code":"TRANSACTION_RPC_SIGNATURE_MISMATCH"}));
        }
        Err(error) => {
            receipt.state = TransactionState::Unknown;
            receipt.error = Some(json!({"code":error.0}));
        }
    }
    let receipt = journal(api)?
        .lock()
        .map_err(|_| err("RECEIPT_LOCK"))?
        .update_solana_if_current(&prior, receipt)?;
    Ok(receipt.public())
}
pub(crate) fn receipt_minimum_slot(receipt: &Receipt) -> Result<u64> {
    let prepared = receipt.preparation["observedSlot"]
        .as_u64()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    let Some(witness) = &receipt.fee_preflight else {
        return Ok(prepared);
    };
    witness["minimumSendContextSlot"]
        .as_u64()
        .filter(|slot| *slot >= prepared)
        .ok_or_else(|| err("RECEIPT_META_MISSING"))
}
fn amount(prepared: &Value, name: &str) -> Result<u64> {
    prepared[name]
        .as_str()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?
        .parse()
        .map_err(|_| err("RECEIPT_META_MISSING"))
}
fn token_balance(
    meta: &Value,
    phase: &str,
    index: usize,
    mint: &str,
    owner: &str,
    missing_zero: bool,
) -> Result<u64> {
    let values = meta[phase]
        .as_array()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    if let Some(item) = values
        .iter()
        .find(|v| v["accountIndex"].as_u64() == Some(index as u64))
    {
        if item["mint"] != mint || item["owner"] != owner {
            return Err(err("RECEIPT_TOKEN_IDENTITY"));
        }
        item["uiTokenAmount"]["amount"]
            .as_str()
            .ok_or_else(|| err("RECEIPT_META_MISSING"))?
            .parse()
            .map_err(|_| err("RECEIPT_META_MISSING"))
    } else if missing_zero {
        Ok(0)
    } else {
        Err(err("RECEIPT_META_MISSING"))
    }
}

fn verify_receipt_token_program(meta: &Value, index: usize, program: Option<&str>) -> Result<()> {
    let program = program
        .filter(|p| {
            matches!(
                *p,
                xone_domain::raydium::TOKEN_PROGRAM | xone_domain::spl_token_2022::PROGRAM
            )
        })
        .ok_or_else(|| err("RECEIPT_TOKEN_IDENTITY"))?;
    for phase in ["preTokenBalances", "postTokenBalances"] {
        let mut entries = meta[phase]
            .as_array()
            .ok_or_else(|| err("RECEIPT_META_MISSING"))?
            .iter()
            .filter(|row| row["accountIndex"].as_u64() == Some(index as u64));
        match entries.next() {
            None if phase == "preTokenBalances" => (),
            Some(row) if row["programId"] == program && entries.next().is_none() => (),
            _ => return Err(err("RECEIPT_TOKEN_IDENTITY")),
        }
    }
    Ok(())
}

// An atomic route never funds its next leg out of the caller's existing
// transit balance. A better fill may leave a credit. Measure it from the
// executed pre-state, including any deposits made since preparation.
fn transit_credit(
    meta: &Value,
    index: usize,
    mint: &str,
    caller: &str,
    creating: bool,
) -> Result<(u64, u64)> {
    let (initial, rent) = executed_account_funding(meta, index, mint, caller, creating, false)?;
    let ending = token_balance(meta, "postTokenBalances", index, mint, caller, false)?;
    let mismatch = || err("RECEIPT_AMOUNT_MISMATCH");
    let credit = ending.checked_sub(initial).ok_or_else(mismatch)?;
    let native = |phase: &str| {
        meta[phase][index]
            .as_u64()
            .ok_or_else(|| err("RECEIPT_META_MISSING"))
    };
    let mut expected = native("preBalances")?
        .checked_add(rent)
        .ok_or_else(mismatch)?;
    if mint == xone_domain::pump_amm::WSOL {
        expected = expected.checked_add(credit).ok_or_else(mismatch)?;
    }
    if native("postBalances")? != expected {
        return Err(mismatch());
    }
    Ok((credit, rent))
}
// Derive rent and effective pre-initialization WSOL from executed metadata.
// A preparation's rent estimate can change before an idempotent ATA create.
fn executed_account_funding(
    meta: &Value,
    index: usize,
    mint: &str,
    owner: &str,
    creating: bool,
    sync_native: bool,
) -> Result<(u64, u64)> {
    let pre = meta["preTokenBalances"]
        .as_array()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    if pre
        .iter()
        .any(|v| v["accountIndex"].as_u64() == Some(index as u64))
    {
        let tokens = token_balance(meta, "preTokenBalances", index, mint, owner, false)?;
        if sync_native && mint == xone_domain::pump_amm::WSOL {
            // SyncNative also credits SOL donated after signing/preflight.
            // Those pre-existing funds must not be charged to this swap.
            let end = token_balance(meta, "postTokenBalances", index, mint, owner, false)?;
            let reserve = meta["postBalances"][index]
                .as_u64()
                .and_then(|v| v.checked_sub(end))
                .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?;
            let effective = meta["preBalances"][index]
                .as_u64()
                .and_then(|v| v.checked_sub(reserve))
                .filter(|v| *v >= tokens)
                .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?;
            return Ok((effective, 0));
        }
        return Ok((tokens, 0));
    }
    if !creating {
        return Err(err("RECEIPT_META_MISSING"));
    }
    let before = meta["preBalances"][index]
        .as_u64()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    let after = meta["postBalances"][index]
        .as_u64()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    let tokens = token_balance(meta, "postTokenBalances", index, mint, owner, false)?;
    let reserve = if mint == xone_domain::pump_amm::WSOL {
        after
            .checked_sub(tokens)
            .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?
    } else {
        after
    };
    Ok((
        if mint == xone_domain::pump_amm::WSOL {
            before.saturating_sub(reserve)
        } else {
            0
        },
        reserve.saturating_sub(before),
    ))
}
fn closed_temporary(meta: &Value, index: usize) -> Result<()> {
    if meta["preBalances"][index].as_u64() != Some(0)
        || meta["postBalances"][index].as_u64() != Some(0)
    {
        return Err(err("RECEIPT_TEMP_ACCOUNT_NOT_CLOSED"));
    }
    for phase in ["preTokenBalances", "postTokenBalances"] {
        if meta[phase]
            .as_array()
            .ok_or_else(|| err("RECEIPT_META_MISSING"))?
            .iter()
            .any(|v| v["accountIndex"].as_u64() == Some(index as u64))
        {
            return Err(err("RECEIPT_TEMP_ACCOUNT_NOT_CLOSED"));
        }
    }
    Ok(())
}
pub(crate) fn receipt_transaction(receipt: &Receipt, tx: &Value) -> Result<SignedTransaction> {
    let wire = tx["transaction"][0]
        .as_str()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    if tx["transaction"][1] != "base64" || decode(wire)? != decode(&receipt.signed_transaction)? {
        return Err(err("RECEIPT_WIRE_MISMATCH"));
    }
    let info = verify(
        &decode(
            receipt.preparation["unsignedTransaction"]
                .as_str()
                .ok_or_else(|| err("RECEIPT_META_MISSING"))?,
        )?,
        &decode(wire)?,
        &receipt.context.caller,
    )?;
    if tx["slot"].as_u64() != receipt.slot {
        return Err(err("RECEIPT_SLOT_MISMATCH"));
    }
    if info.signature != receipt.signature || info.transaction_sha256 != receipt.transaction_sha256
    {
        return Err(err("RECEIPT_WIRE_MISMATCH"));
    }
    Ok(info)
}
fn settlement(receipt: &Receipt, tx: &Value) -> Result<Value> {
    let info = receipt_transaction(receipt, tx)?;
    let p = &receipt.preparation;
    let c = &receipt.context;
    let meta = &tx["meta"];
    if meta.get("err") != Some(&Value::Null) {
        return Err(err("RECEIPT_ONCHAIN_FAILURE"));
    }
    let index = |key: &str| {
        info.account_keys
            .iter()
            .position(|v| v == key)
            .ok_or_else(|| err("RECEIPT_META_MISSING"))
    };
    let source = index(
        p["sourceTokenAccount"]
            .as_str()
            .ok_or_else(|| err("RECEIPT_META_MISSING"))?,
    )?;
    let destination = index(
        p["destinationTokenAccount"]
            .as_str()
            .ok_or_else(|| err("RECEIPT_META_MISSING"))?,
    )?;
    let native_before = meta["preBalances"][0]
        .as_u64()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    let native_after = meta["postBalances"][0]
        .as_u64()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    let fee = meta["fee"]
        .as_u64()
        .ok_or_else(|| err("RECEIPT_META_MISSING"))?;
    let (source_initial, source_rent) = if p["refundWrappedSource"] == true {
        closed_temporary(meta, source)?;
        (0, 0)
    } else if p["sourceNativeSol"] == true {
        (0, 0)
    } else {
        executed_account_funding(
            meta,
            source,
            &c.sell_token,
            &c.caller,
            p["sourceAccountCreation"] == true,
            amount(p, "wrapLamports")? > 0,
        )?
    };
    let (destination_initial, destination_rent) = if p["unwrapDestinationSol"] == true {
        closed_temporary(meta, destination)?;
        (0, 0)
    } else if p["destinationNativeSol"] == true {
        (0, 0)
    } else {
        executed_account_funding(
            meta,
            destination,
            &c.buy_token,
            &c.recipient,
            p["accountCreation"] == true,
            false,
        )?
    };
    let mut persistent = source_rent
        .checked_add(destination_rent)
        .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?;
    let mut intermediate_credits = Vec::new();
    for key in xone_execution_preparation::solana_intermediate_accounts(p)? {
        let account = index(key.address)?;
        verify_receipt_token_program(meta, account, Some(key.token_program))?;
        let (credit, rent) = transit_credit(meta, account, key.mint, &c.caller, key.created)?;
        persistent = persistent
            .checked_add(rent)
            .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?;
        intermediate_credits.push(json!({"address":key.address,"mint":key.mint,"creditedTokenAmount":credit.to_string(),"rentDepositNative":rent.to_string()}));
    }
    if p["operation"] == xone_execution_preparation::SOLANA_CLASSIC_ATOMIC_ROUTE {
        verify_receipt_token_program(meta, source, p["sourceTokenProgram"].as_str())?;
        verify_receipt_token_program(meta, destination, p["destinationTokenProgram"].as_str())?;
    }
    let paid = if p["refundWrappedSource"] == true
        || (p["sourceNativeSol"] == true && c.sell_token == xone_domain::pump::NATIVE_SOL)
    {
        u128::from(native_before)
            .checked_sub(u128::from(native_after) + u128::from(fee) + u128::from(persistent))
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?
    } else {
        let start = source_initial;
        let end = token_balance(
            meta,
            "postTokenBalances",
            source,
            &c.sell_token,
            &c.caller,
            false,
        )?;
        start
            .checked_add(amount(p, "wrapLamports")?)
            .and_then(|v| v.checked_sub(end))
            .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?
    };
    let received = if p["unwrapDestinationSol"] == true
        || (p["destinationNativeSol"] == true && c.buy_token == xone_domain::pump::NATIVE_SOL)
    {
        (u128::from(native_after) + u128::from(fee) + u128::from(persistent))
            .checked_sub(u128::from(native_before))
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?
    } else {
        let start = destination_initial;
        let end = token_balance(
            meta,
            "postTokenBalances",
            destination,
            &c.buy_token,
            &c.recipient,
            false,
        )?;
        end.checked_sub(start)
            .ok_or_else(|| err("RECEIPT_AMOUNT_MISMATCH"))?
    };
    settlement_summary(
        receipt,
        paid,
        received,
        fee,
        persistent,
        i128::from(native_after) - i128::from(native_before),
        intermediate_credits,
    )
}

// The RPC reader and journal replay must apply the same swap limits and
// rebuild the same public economics from actual (not estimated) amounts.
pub(crate) fn settlement_summary(
    receipt: &Receipt,
    paid: u64,
    received: u64,
    fee: u64,
    persistent: u64,
    payer_delta: i128,
    intermediate_credits: Vec<Value>,
) -> Result<Value> {
    let p = &receipt.preparation;
    let c = &receipt.context;
    let mismatch = || err("RECEIPT_AMOUNT_MISMATCH");
    if receipt.schema_version == 5
        && (!matches!(p["quoteKind"].as_str(), Some("EXACT_IN" | "EXACT_OUT"))
            || p.get("minBuyAmount").is_none())
    {
        return Err(mismatch());
    }
    // Native input/output and temporary WSOL closures are reconciled by
    // native_economics. For SPL-only fills the payer funds retained wraps too.
    if p["operation"] == xone_execution_preparation::SOLANA_CLASSIC_ATOMIC_ROUTE
        || (receipt.schema_version == 5
            && p["sourceNativeSol"] != true
            && p["destinationNativeSol"] != true
            && p["refundWrappedSource"] != true
            && p["unwrapDestinationSol"] != true)
    {
        let wrap = amount(p, "wrapLamports")?;
        if payer_delta != -i128::from(fee) - i128::from(persistent) - i128::from(wrap) {
            return Err(mismatch());
        }
    }
    let minimum = if p.get("minBuyAmount").is_some() {
        amount(p, "minBuyAmount")?
    } else if p["quoteKind"] == "EXACT_OUT" {
        amount(p, "quotedOutput")?
    } else {
        u64::try_from(
            u128::from(amount(p, "quotedOutput")?)
                * u128::from(10000u16.checked_sub(c.slippage_bps).ok_or_else(mismatch)?)
                / 10000,
        )
        .map_err(|_| err("RECEIPT_AMOUNT_MISMATCH"))?
    };
    if paid == 0
        || (p["quoteKind"] == "EXACT_IN" && paid != amount(p, "quotedInput")?)
        || paid > amount(p, "requiredInput")?
        || received < minimum
    {
        return Err(err("RECEIPT_AMOUNT_MISMATCH"));
    }
    let mut observation = json!({"verified":true,"actualInput":paid.to_string(),"actualOutput":received.to_string(),"minBuyAmount":minimum.to_string(),"maxSellAmount":p["requiredInput"],"feeLamports":fee.to_string(),"actualPersistentRentLamports":persistent.to_string(),"payerLamportDelta":payer_delta.to_string(),"settlementAsset":p["settlementAsset"],"transactionSha256":receipt.transaction_sha256});
    if !intermediate_credits.is_empty() {
        observation["intermediateAccounts"] = json!(intermediate_credits);
    }
    let costs =
        native_economics::evaluated(c, p, &observation, native_economics::Source::RpcReceipt)?;
    observation["costs"] = costs;
    Ok(observation)
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReceiptQuery {
    #[serde(default)]
    verify_block: bool,
}

pub(crate) async fn receipt(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(signature): Path<String>,
    Query(query): Query<ReceiptQuery>,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    let record = journal(&api)
        .map_err(failure)?
        .lock()
        .map_err(|_| failure(err("RECEIPT_LOCK")))?
        .get(&signature)
        .ok_or_else(|| failure(err("RECEIPT_NOT_FOUND")))?;
    let current = if query.verify_block {
        verify_legacy_block(&api, &record).await
    } else {
        refresh(&api, &record).await
    }
    .map_err(failure)?;
    Ok(Json(current.public()))
}

async fn transaction_metadata(
    api: &Api,
    url: &str,
    record: &Receipt,
    status: &str,
) -> Result<Value> {
    rpc_at(
        api,
        url,
        "getTransaction",
        json!([record.signature, {"encoding":"base64","commitment":status,"maxSupportedTransactionVersion":0}]),
    ).await
}

fn can_witness(record: &Receipt) -> bool {
    matches!(
        record.state,
        TransactionState::Finalized | TransactionState::Failed
    )
}

fn requires_pair(api: &Api, chain_key: &str, preparation: &Value) -> bool {
    // Removing the fallback after a multi-source preparation must not silently
    // turn a two-node observation into a single-node finalization.
    preparation["rpcSourceSelection"]["configuredSources"]
        .as_u64()
        .is_some_and(|n| n > 1)
        || api
            .config
            .config
            .chains
            .iter()
            .any(|chain| chain.key == chain_key && chain.rpc_urls.len() > 1)
}

fn needs_pair(api: &Api, record: &Receipt) -> bool {
    requires_pair(api, &record.context.chain_key, &record.preparation)
        || record
            .error
            .as_ref()
            .is_some_and(|e| e.get("expiryReview").is_some())
        || record
            .fee_preflight
            .as_ref()
            .is_some_and(|fee| fee["finalizedBlockReview"]["witnessFingerprint"].is_string())
}

fn witness_endpoint<'a>(
    api: &'a Api,
    key: &str,
    primary: &str,
    fingerprint: Option<&str>,
) -> Result<&'a str> {
    api.config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == key)
        .and_then(|chain| {
            chain.rpc_urls.iter().find(|url| {
                fingerprint
                    .is_none_or(|id| xone_execution_preparation::solana_rpc_fingerprint(url) == id)
                    && xone_config::validate_solana_receipt_witness(primary, url).is_ok()
            })
        })
        .map(String::as_str)
        .ok_or_else(|| err("RECEIPT_WITNESS_NOT_DISTINCT"))
}

fn should_refresh(api: &Api, record: &Receipt) -> bool {
    record.state.refreshable()
        || (can_witness(record) && record.witness.is_none() && needs_pair(api, record))
}

// A finalized signature status identifies a slot, not the block on that fork.
// Bind the ordered list of first signatures without persisting other transactions.
fn block_membership(block: &Value, slot: u64, signature: &str) -> Result<Value> {
    let mismatch = || err("RECEIPT_WITNESS_MISMATCH");
    if block.is_null() {
        return Err(err("RECEIPT_WITNESS_UNAVAILABLE"));
    }
    for key in ["blockhash", "previousBlockhash"] {
        block[key]
            .as_str()
            .filter(|s| execution_receipts::valid_blockhash(s))
            .ok_or_else(mismatch)?;
    }
    let parent = block["parentSlot"]
        .as_u64()
        .filter(|n| *n < slot)
        .ok_or_else(mismatch)?;
    if block["blockhash"] == block["previousBlockhash"] || !block["transactions"].is_null() {
        return Err(mismatch());
    }
    let signatures = block["signatures"]
        .as_array()
        .filter(|items| {
            !items.is_empty() && items.len() <= execution_receipts::MAX_BLOCK_SIGNATURES
        })
        .ok_or_else(mismatch)?;
    let mut seen = std::collections::HashSet::with_capacity(signatures.len());
    let mut index = None;
    for (i, entry) in signatures.iter().enumerate() {
        let value = entry
            .as_str()
            .filter(|s| (64..=88).contains(&s.len()))
            .ok_or_else(mismatch)?;
        // Base58 preserves leading zeros. Exact decoded width rules out padding.
        let mut bytes = [0u8; 64];
        if !seen.insert(value)
            || bs58::decode(value).onto(&mut bytes).ok() != Some(64)
            || bytes == [0; 64]
        {
            return Err(mismatch());
        }
        if value == signature {
            index = Some(i);
        }
    }
    let index = index.ok_or_else(mismatch)?;
    let digest = xone_domain::hash(signatures)?;
    Ok(json!({
        "blockhash": block["blockhash"], "previousBlockhash": block["previousBlockhash"],
        "parentSlot": parent, "signatureIndex": index, "signatureCount": signatures.len(),
        "signaturesHash": digest
    }))
}

async fn finalized_block(api: &Api, url: &str, slot: u64, record: &Receipt) -> Result<Value> {
    let block = rpc_at(
        api,
        url,
        "getBlock",
        json!([slot, {
            "commitment":"finalized", "transactionDetails":"signatures",
            "rewards":false, "maxSupportedTransactionVersion":0
        }]),
    )
    .await
    .map_err(|e| match e.0.as_str() {
        "TRANSACTION_RPC_UNAVAILABLE" => err("RECEIPT_WITNESS_UNAVAILABLE"),
        "TRANSACTION_RPC_LIMIT" if record.schema_version >= 4 => err("RECEIPT_WITNESS_UNAVAILABLE"),
        _ => err("RECEIPT_WITNESS_MISMATCH"),
    })?;
    block_membership(&block, slot, &record.signature)
}

async fn verify_legacy_block(api: &Api, prior: &Receipt) -> Result<Receipt> {
    let proof = prior
        .witness
        .as_ref()
        .filter(|_| can_witness(prior))
        .ok_or_else(|| err("RECEIPT_WITNESS_UNAVAILABLE"))?;
    if proof.get("block").is_some() {
        return Ok(prior.clone());
    }
    // The journal already checked the original primary against the preparation.
    // Pin both roles even if the configured URLs have since been reordered.
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == prior.context.chain_key)
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    let endpoint = |key: &str| {
        chain
            .rpc_urls
            .iter()
            .find(|url| proof[key] == xone_execution_preparation::solana_rpc_fingerprint(url))
            .map(String::as_str)
    };
    let primary = endpoint("primaryFingerprint").ok_or_else(|| err("RECEIPT_WITNESS_MISMATCH"))?;
    let witness = endpoint("witnessFingerprint")
        .filter(|url| xone_config::validate_solana_receipt_witness(primary, url).is_ok())
        .ok_or_else(|| err("RECEIPT_WITNESS_NOT_DISTINCT"))?;
    refresh_from(api, prior, primary, Some(witness)).await
}

async fn refresh(api: &Api, prior: &Receipt) -> Result<Receipt> {
    if !should_refresh(api, prior) {
        return Ok(prior.clone());
    }
    let key = &prior.context.chain_key;
    let Some(review) = prior
        .fee_preflight
        .as_ref()
        .and_then(|fee| fee.get("finalizedBlockReview"))
        .or_else(|| prior.error.as_ref()?.get("expiryReview"))
    else {
        return refresh_from(
            api,
            prior,
            rpc_endpoint(api, key, Some(&prior.preparation))?,
            None,
        )
        .await;
    };
    let primary = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == *key)
        .and_then(|chain| {
            chain.rpc_urls.iter().find(|url| {
                review["primaryFingerprint"]
                    == xone_execution_preparation::solana_rpc_fingerprint(url)
            })
        })
        .ok_or_else(|| err("PREPARATION_RPC_SOURCE_CHANGED"))?;
    let witness = review["witnessFingerprint"]
        .as_str()
        .or_else(|| prior.error.as_ref()?["expiryReview"]["witnessFingerprint"].as_str())
        .map(|id| witness_endpoint(api, key, primary, Some(id)))
        .transpose()?;
    refresh_from(api, prior, primary, witness).await
}

// Both single and paginated reconciliation operate on a snapshot, never
// holding the journal lock while waiting for the node.
async fn refresh_from(
    api: &Api,
    prior: &Receipt,
    primary: &str,
    pinned_witness: Option<&str>,
) -> Result<Receipt> {
    let paired = pinned_witness.is_some() || needs_pair(api, prior);
    let mode = if paired {
        Observer::Primary
    } else {
        Observer::Single
    };
    let (mut record, meta) = observe(api, primary, prior, mode).await?;
    // A lagging height with no signature cannot invalidate an earlier
    // finalized expiry observation or release its pinned pair.
    if record.state == TransactionState::Unknown
        && prior
            .error
            .as_ref()
            .is_some_and(|e| e.get("expiryReview").is_some())
    {
        return Err(err("RECEIPT_WITNESS_UNAVAILABLE"));
    }
    // A single inconsistent response must not permanently seal the journal
    // when the chain is configured for paired observation.
    if paired && record.state == TransactionState::SettlementMismatch {
        return Err(err("RECEIPT_WITNESS_MISMATCH"));
    }
    if can_witness(prior) {
        let mut original = prior.clone();
        original.updated_at_ms = record.updated_at_ms;
        if original != record {
            return Err(err("RECEIPT_WITNESS_MISMATCH"));
        }
    }
    let resolve_witness = || match pinned_witness {
        Some(url) => Ok(url),
        None => witness_endpoint(api, &prior.context.chain_key, primary, None),
    };
    if paired && record.state == TransactionState::Expired {
        record.error = Some(review_expiry(api, primary, resolve_witness()?, &record).await?);
    } else if paired && can_witness(&record) {
        let witness = resolve_witness()?;
        let (mut other, other_meta) = observe(api, witness, prior, Observer::Witness)
            .await
            .map_err(|error| match error.0.as_str() {
                "TRANSACTION_RPC_UNAVAILABLE" | "RECEIPT_WITNESS_UNAVAILABLE" => {
                    err("RECEIPT_WITNESS_UNAVAILABLE")
                }
                _ => err("RECEIPT_WITNESS_MISMATCH"),
            })?;
        if other.state == TransactionState::ReceiptPending {
            return Err(err("RECEIPT_WITNESS_UNAVAILABLE"));
        }
        // Each node must independently pass transaction verification, settlement
        // or rollback accounting. Also compare metadata outside the quote amounts.
        other.updated_at_ms = record.updated_at_ms;
        if record != other || meta.is_none() || meta != other_meta {
            return Err(err("RECEIPT_WITNESS_MISMATCH"));
        }
        let slot = record.slot.ok_or_else(|| err("RECEIPT_WITNESS_MISMATCH"))?;
        let block = settlement_chain::paired_block(api, primary, witness, slot, &record).await?;
        record.witness = Some(record.block_witness_for(
            &xone_execution_preparation::solana_rpc_fingerprint(primary),
            &xone_execution_preparation::solana_rpc_fingerprint(witness),
            &block,
        )?);
    }
    journal(api)?
        .lock()
        .map_err(|_| err("RECEIPT_LOCK"))?
        .update_solana_if_current(prior, record)
}

#[derive(PartialEq)]
enum Observer {
    Single,
    Primary,
    Witness,
}

async fn signature_status(
    api: &Api,
    url: &str,
    signature: &str,
    minimum_slot: u64,
) -> Result<(u64, Value)> {
    let mut response = rpc_at(
        api,
        url,
        "getSignatureStatuses",
        json!([[signature],{"searchTransactionHistory":true}]),
    )
    .await?;
    let status_context_slot = response["context"]["slot"]
        .as_u64()
        .filter(|slot| *slot >= minimum_slot)
        .ok_or_else(|| err("RECEIPT_STALE_RPC"))?;
    let values = response
        .get_mut("value")
        .and_then(Value::as_array_mut)
        .filter(|v| v.len() == 1)
        .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
    Ok((status_context_slot, values[0].take()))
}

async fn expiry_observation(
    api: &Api,
    url: &str,
    record: &Receipt,
    minimum_slot: u64,
    last_valid: u64,
) -> Result<(u64, u64)> {
    let unavailable = || err("RECEIPT_WITNESS_UNAVAILABLE");
    let genesis = rpc_at(api, url, "getGenesisHash", json!([]))
        .await
        .map_err(|_| unavailable())?;
    if genesis.as_str().ok_or_else(unavailable)? != record.genesis_hash {
        return Err(err("RECEIPT_WITNESS_MISMATCH"));
    }
    // Query both history surfaces after finalized expiry, never reuse the
    // earlier status that prompted the primary's confirmed height check.
    let height = rpc_at(
        api,
        url,
        "getBlockHeight",
        json!([{"commitment":"finalized","minContextSlot":minimum_slot}]),
    )
    .await
    .map_err(|_| unavailable())?
    .as_u64()
    .filter(|height| *height > last_valid)
    .ok_or_else(unavailable)?;
    let (slot, status) = signature_status(api, url, &record.signature, minimum_slot)
        .await
        .map_err(|_| unavailable())?;
    if !status.is_null()
        || !transaction_metadata(api, url, record, "finalized")
            .await
            .map_err(|_| unavailable())?
            .is_null()
    {
        return Err(err("RECEIPT_WITNESS_MISMATCH"));
    }
    Ok((height, slot))
}

async fn review_expiry(api: &Api, primary: &str, witness: &str, record: &Receipt) -> Result<Value> {
    let minimum_slot = receipt_minimum_slot(record)?;
    let last_valid = record.preparation["lastValidBlockHeight"]
        .as_u64()
        .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
    let deadline = Duration::from_millis(api.config.config.api.quote_timeout_ms.clamp(1000, 15000));
    let ((height, slot), (other_height, other_slot)) = tokio::time::timeout(deadline, async {
        tokio::try_join!(
            expiry_observation(api, primary, record, minimum_slot, last_valid),
            expiry_observation(api, witness, record, minimum_slot, last_valid),
        )
    })
    .await
    .map_err(|_| err("RECEIPT_WITNESS_UNAVAILABLE"))??;
    record.expiry_review_for(
        &xone_execution_preparation::solana_rpc_fingerprint(primary),
        &xone_execution_preparation::solana_rpc_fingerprint(witness),
        height,
        other_height,
        slot,
        other_slot,
    )
}

async fn observe(
    api: &Api,
    url: &str,
    prior: &Receipt,
    mode: Observer,
) -> Result<(Receipt, Option<Value>)> {
    let mut record = prior.clone();
    let mut metadata = None;
    genesis_at(api, url, &record.genesis_hash).await?;
    let minimum_slot = receipt_minimum_slot(&record)?;
    let (status_context_slot, value) =
        signature_status(api, url, &prior.signature, minimum_slot).await?;
    if mode == Observer::Witness
        && (value.is_null()
            || matches!(
                value["confirmationStatus"].as_str(),
                Some("processed" | "confirmed")
            ))
    {
        return Err(err("RECEIPT_WITNESS_UNAVAILABLE"));
    }
    if mode != Observer::Single
        && value["confirmationStatus"] == "finalized"
        && !value["confirmations"].is_null()
    {
        return Err(err("RECEIPT_WITNESS_MISMATCH"));
    }
    record.updated_at_ms = now_ms();
    record.settlement = None;
    record.failure_fee = None;
    record.confirmation_status = None;
    record.slot = None;
    if value.is_null() {
        let height = rpc_at(
            api,
            url,
            "getBlockHeight",
            json!([{"commitment":"confirmed","minContextSlot":minimum_slot}]),
        )
        .await?
        .as_u64()
        .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
        record.state = if height
            > record.preparation["lastValidBlockHeight"]
                .as_u64()
                .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?
        {
            TransactionState::Expired
        } else {
            TransactionState::Unknown
        };
        record.error = Some(json!({"code":"SIGNATURE_NOT_OBSERVED","height":height}));
    } else {
        let status = value["confirmationStatus"]
            .as_str()
            .filter(|v| ["processed", "confirmed", "finalized"].contains(v))
            .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
        record.confirmation_status = Some(status.into());
        record.slot = Some(
            value["slot"]
                .as_u64()
                .filter(|slot| (minimum_slot..=status_context_slot).contains(slot))
                .ok_or_else(|| err("RECEIPT_STALE_RPC"))?,
        );
        record.error = None;
        let onchain_error = value
            .get("err")
            .ok_or_else(|| err("TRANSACTION_RPC_INVALID"))?;
        if !onchain_error.is_null() {
            record.state = TransactionState::ReceiptPending;
            record.error =
                Some(json!({"code":"ONCHAIN_TRANSACTION_FAILED","detail":onchain_error}));
            if status != "processed" {
                let mut tx = transaction_metadata(api, url, prior, status).await?;
                if tx.is_null() {
                    record.error.as_mut().unwrap()["feeVerificationError"] =
                        "RECEIPT_META_MISSING".into();
                } else {
                    match failure_fees::observed(&record, &tx, onchain_error) {
                        Ok(fee) => {
                            record.failure_fee = Some(fee);
                            if status == "finalized" {
                                record.state = TransactionState::Failed;
                                metadata = Some(tx["meta"].take());
                            }
                        }
                        Err(error) => {
                            if !error.0.ends_with("MISSING") {
                                record.state = TransactionState::SettlementMismatch;
                            }
                            record.error.as_mut().unwrap()["feeVerificationError"] = error.0.into();
                        }
                    }
                }
            }
        } else if status == "processed" {
            record.state = TransactionState::Processed;
        } else {
            let mut tx = transaction_metadata(api, url, prior, status).await?;
            if tx.is_null() {
                record.state = TransactionState::ReceiptPending;
                record.error = Some(json!({"code":"RECEIPT_META_MISSING"}));
            } else {
                match settlement(&record, &tx) {
                    Ok(value) => {
                        record.settlement = Some(value);
                        record.state = if status == "finalized" {
                            metadata = Some(tx["meta"].take());
                            TransactionState::Finalized
                        } else {
                            TransactionState::Confirmed
                        };
                    }
                    Err(error) => {
                        record.state = if error.0.ends_with("MISSING") {
                            TransactionState::ReceiptPending
                        } else {
                            TransactionState::SettlementMismatch
                        };
                        record.error = Some(json!({"code":error.0}));
                    }
                }
            }
        }
    }
    Ok((record, metadata))
}

#[cfg(test)]
mod funding_tests {
    use super::*;
    fn metadata(mint: &str, prefund: u64, post: u64, tokens: u64) -> Value {
        json!({"preBalances":[prefund],"postBalances":[post],"preTokenBalances":[],
            "postTokenBalances":[{"accountIndex":0,"mint":mint,"owner":"user","uiTokenAmount":{"amount":tokens.to_string()}}]})
    }
    #[test]
    fn route_token_program_must_match_each_unique_account_row() {
        for program in [
            xone_domain::raydium::TOKEN_PROGRAM,
            xone_domain::spl_token_2022::PROGRAM,
        ] {
            let mut meta = metadata("base", 0, 42, 7);
            let check = |m: &Value| verify_receipt_token_program(m, 0, Some(program));
            assert!(check(&meta).is_err());
            meta["postTokenBalances"][0]["programId"] = program.into();
            check(&meta).unwrap();
            meta["preTokenBalances"] = meta["postTokenBalances"].clone();
            check(&meta).unwrap();
            for phase in ["preTokenBalances", "postTokenBalances"] {
                let mut changed = meta.clone();
                changed[phase][0]["programId"] = "wrong".into();
                assert!(check(&changed).is_err());
                changed[phase] = json!([meta[phase][0], meta[phase][0]]);
                assert!(check(&changed).is_err());
            }
        }
    }
    #[test]
    fn route_transit_uses_executed_opening_balance_and_preserves_lamports() {
        let wsol = xone_domain::pump_amm::WSOL;
        for mint in ["base", wsol] {
            let post = if mint == wsol { 109 } else { 107 };
            let mut meta = metadata(mint, 107, post, 9);
            meta["preTokenBalances"] = meta["postTokenBalances"].clone();
            meta["preTokenBalances"][0]["uiTokenAmount"]["amount"] = "7".into();
            let check = |m: &Value| transit_credit(m, 0, mint, "user", true);
            assert_eq!(check(&meta).unwrap(), (2, 0));
            meta["postBalances"][0] = (post - 1).into();
            assert!(check(&meta).is_err());
            meta["postBalances"][0] = post.into();
            meta["postTokenBalances"][0]["uiTokenAmount"]["amount"] = "6".into();
            assert!(check(&meta).is_err());
        }
        let prefunded = metadata(wsol, 107, 109, 9);
        assert_eq!(
            transit_credit(&prefunded, 0, wsol, "user", true).unwrap(),
            (2, 0)
        );
        let created = metadata(wsol, 42, 109, 9);
        assert_eq!(
            transit_credit(&created, 0, wsol, "user", true).unwrap(),
            (9, 58)
        );
    }
    #[test]
    fn actual_rent_and_wsol_prefund_come_from_executed_balances() {
        let mint = xone_domain::pump_amm::WSOL;
        for prefund in [0, 1, 2_039_281, 3_000_000] {
            let m = metadata(mint, prefund, 3_039_280, 1_000_000);
            assert_eq!(
                executed_account_funding(&m, 0, mint, "user", true, false).unwrap(),
                (
                    prefund.saturating_sub(2_039_280),
                    2_039_280u64.saturating_sub(prefund)
                )
            );
        }
        for prefund in [0, 1, 2_039_281] {
            let m = metadata("base", prefund, 2_039_280.max(prefund), 1000);
            assert_eq!(
                executed_account_funding(&m, 0, "base", "user", true, false).unwrap(),
                (0, 2_039_280u64.saturating_sub(prefund))
            );
        }
    }
    #[test]
    fn already_created_ata_is_idempotent_but_identity_and_metadata_remain_required() {
        let mint = xone_domain::pump_amm::WSOL;
        let mut m = metadata(mint, 2_039_289, 2_039_287, 7);
        m["preTokenBalances"] =
            json!([{"accountIndex":0,"mint":mint,"owner":"user","uiTokenAmount":{"amount":"9"}}]);
        assert_eq!(
            executed_account_funding(&m, 0, mint, "user", true, false).unwrap(),
            (9, 0)
        );
        assert!(executed_account_funding(&m, 0, mint, "wrong-user", true, false).is_err());
        m["preTokenBalances"] = json!([]);
        assert!(executed_account_funding(&m, 0, mint, "user", false, false).is_err());
        m["postBalances"][0] = json!(1);
        assert!(executed_account_funding(&m, 0, mint, "user", true, false).is_err());
    }
    #[test]
    fn sync_native_race_credits_preexisting_sol_without_relabeling_it_as_trade() {
        let mint = xone_domain::pump_amm::WSOL;
        let mut m = metadata(mint, 2_039_299, 2_039_296, 16);
        m["preTokenBalances"] =
            json!([{"accountIndex":0,"mint":mint,"owner":"user","uiTokenAmount":{"amount":"9"}}]);
        let (initial, rent) = executed_account_funding(&m, 0, mint, "user", false, true).unwrap();
        assert_eq!((initial, rent), (19, 0));
        assert_eq!(initial + 1 - 16, 4); // immutable transfer 1, actual swap input 4
        assert_eq!(
            executed_account_funding(&m, 0, mint, "user", false, false).unwrap(),
            (9, 0)
        );
    }
    #[test]
    fn temporary_accounts_must_start_absent_and_finish_closed() {
        let mut m = json!({"preBalances":[0],"postBalances":[0],"preTokenBalances":[],"postTokenBalances":[]});
        assert!(closed_temporary(&m, 0).is_ok());
        m["preBalances"][0] = json!(1);
        assert!(closed_temporary(&m, 0).is_err());
        m["preBalances"][0] = json!(0);
        m["postBalances"][0] = json!(1);
        assert!(closed_temporary(&m, 0).is_err());
        m["postBalances"][0] = json!(0);
        m["postTokenBalances"] = json!([{"accountIndex":0}]);
        assert!(closed_temporary(&m, 0).is_err());
    }
}

#[cfg(test)]
mod fee_context_tests {
    use super::*;
    #[test]
    fn preflight_floor_accepts_legacy_and_uses_newer_bound_fee_context() {
        assert_eq!(
            minimum_preflight_slot(&json!({"observedSlot":40})).unwrap(),
            40
        );
        let prepared = json!({"observedSlot":40,"feeLamports":"5000","costs":{"modelVersion":"xone-solana-native-cost/1","status":"MESSAGE_BOUND_RPC_ESTIMATE","accountObservedSlot":40,"feeMinimumContextSlot":40,"feeObservedSlot":42,"networkFeeNative":"5000"}});
        assert_eq!(minimum_preflight_slot(&prepared).unwrap(), 42);
        for (key, value) in [
            ("modelVersion", json!("unknown")),
            ("status", json!("UNAVAILABLE")),
            ("accountObservedSlot", json!(39)),
            ("feeMinimumContextSlot", json!(41)),
            ("feeObservedSlot", json!(39)),
            ("feeObservedSlot", json!("42")),
            ("feeObservedSlot", Value::Null),
            ("networkFeeNative", json!("5001")),
        ] {
            let mut bad = prepared.clone();
            bad["costs"][key] = value;
            assert!(minimum_preflight_slot(&bad).is_err(), "{key}");
        }
        assert!(minimum_preflight_slot(&json!({"observedSlot":"40"})).is_err());
        assert!(minimum_preflight_slot(&json!({"observedSlot":40,"costs":null})).is_err());
    }
}
