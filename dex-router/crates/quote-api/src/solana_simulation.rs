//! Quote/preparation commitment around the isolated local SBF worker.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

mod route_binding;
#[cfg(test)]
mod solana_block_tests;
pub(super) use route_binding::verify_route_binding;

const QUOTE_SIMULATOR: &str = "xone-solana-sbf-versioned-bank/1";

pub(super) fn has_versioned_bank(view: &QuoteView) -> bool {
    serde_json::from_str::<Value>(&view.source)
        .is_ok_and(|source| source["kind"] == "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK")
}

pub(super) fn is_verified_quote(quote: &Value) -> bool {
    let verification = &quote["verification"];
    verification["level"] == "VERIFIED" && verification["simulatorVersion"] == QUOTE_SIMULATOR
}

pub(super) fn verified_pool_exclusion(
    engine: Option<&xone_simulation::solana_sbf::Engine>,
    genesis_hash: &str,
    pool: &xone_domain::Pool,
) -> Option<&'static str> {
    engine
        .is_some_and(|engine| !engine.available(pool, genesis_hash))
        .then_some("SBF_BANK_NOT_COVERED")
}

pub(super) fn verify_quote(
    api: &Api,
    view: &QuoteView,
    context: &Context,
    expires: u64,
    quote: &mut Value,
) -> Result<Value> {
    let _simulation = crate::quote_metrics::Stage::Simulation.start();
    let attempt = api.metrics.final_checks.begin_solana();
    attempt.finish(verify_selected_execution(api, view, context, expires, quote))
}

fn verify_selected_execution(
    api: &Api,
    view: &QuoteView,
    context: &Context,
    expires: u64,
    quote: &mut Value,
) -> Result<Value> {
    api.check_view(view)?;
    if api.replica.view(&context.chain_key)?.view_id != view.view_id {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    if expires <= now_ms() {
        return Err(err("QUOTE_EXPIRED"));
    }
    let ranking = &quote["quality"]["costRanking"];
    let evidence = &ranking["selectedExecution"];
    if evidence.is_null() {
        return Err(err(if ranking["simulationBudgetExhausted"] == true {
            "BUDGET_EXHAUSTED"
        } else {
            "INDEPENDENT_SIMULATION_UNAVAILABLE"
        }));
    }
    let bad = || err("SOLANA_CANDIDATE_COST_BINDING");
    let plan_hash = quote["planHash"].as_str().ok_or_else(bad)?;
    if ranking["version"] != "xone-solana-candidate-execution-costs/1"
        || ranking["selectedPlanHash"] != plan_hash
        || ranking["candidateExecutions"][plan_hash] != *evidence
        || evidence["quoteViewId"] != view.view_id
        || !evidence["unsignedTransactionSha256"].as_str().is_some_and(valid_candidate_hash)
        || !evidence["workerHash"].as_str().is_some_and(valid_candidate_hash)
        || !evidence["runtimeManifestSha256"].as_str().is_some_and(valid_candidate_hash)
    {
        return Err(bad());
    }
    let input = quote["consumedIn"].as_str().ok_or_else(bad)?.parse()?;
    let output = quote["grossBuyAmount"].as_str().ok_or_else(bad)?.parse()?;
    verify_route_binding(quote, evidence)?;
    candidate_costs::audited_solana_fee(
        evidence, context, plan_hash, &input, &output,
        quote["kind"] == "EXACT_OUT", &view.reference,
    )?;
    let evidence = evidence.clone();
    quote["verification"] = json!({
        "level":"VERIFIED","success":true,"planHash":plan_hash,
        "simulatorVersion":QUOTE_SIMULATOR,"evidenceId":hash(&evidence)?,
        "executionContextBlockHash":view.reference.block.hash,
    });
    Ok(evidence)
}

fn unsigned_transaction_digest(result: &Value) -> Result<String> {
    let wire = result["unsignedTransaction"]
        .as_str()
        .and_then(|value| STANDARD.decode(value).ok())
        .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?;
    Ok(format!("{:x}", Sha256::digest(wire)))
}

pub(super) fn bind_verified_preparation(
    cached: &local_simulation::Selection,
    result: &mut Value,
) -> Result<()> {
    let quote = cached.response();
    if !is_verified_quote(quote) {
        return Ok(());
    }
    let bad = || err("SBF_CAPTURE_BINDING_INVALID");
    let evidence = cached.quote_verification_evidence().ok_or_else(bad)?;
    if result["ready"] != true
        || quote["verification"]["evidenceId"] != hash(evidence)?
        || evidence["planHash"] != result["planHash"]
        || evidence["quoteViewId"] != result["quoteViewId"]
        || evidence["snapshotRef"] != result["snapshotRef"]
        || evidence["routeLegs"] != result["routeLegs"]
        || evidence["routePathEnds"] != result["routePathEnds"]
        || evidence["routeAtaCreations"] != result["routeAtaCreations"]
        || evidence["feeBank"] != fee_bank(result, &cached.view().reference.block)?
        || evidence["unsignedTransactionSha256"] != unsigned_transaction_digest(result)?
    {
        return Err(bad());
    }
    result["quoteVerificationEvidenceId"] = quote["verification"]["evidenceId"].clone();
    Ok(())
}
#[derive(Clone)]
pub(crate) struct Prepared {
    pub view: Arc<QuoteView>,
    pub context: Context,
    pub pool: xone_domain::Pool,
    pub route: Vec<xone_domain::Pool>,
    pub result: Value,
    pub evidence: Option<Value>,
    pub accounts: Option<Arc<xone_execution_preparation::AccountSnapshot>>,
    account_bytes: usize,
}

pub(super) fn bind_account_capture(
    result: &mut Value,
    accounts: Option<&xone_execution_preparation::FrozenAccountSnapshot>,
) -> Result<()> {
    if let Some(accounts) = accounts {
        if result["costs"]["accountSnapshotHash"] != accounts.digest() {
            return Err(err("SBF_CAPTURE_BINDING_INVALID"));
        }
        result["accountSnapshot"] = accounts.summary();
    }
    result
        .as_object_mut()
        .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?
        .remove("preparationHash");
    result["preparationHash"] = hash(result)?.into();
    Ok(())
}
pub(crate) fn store(
    api: &Api,
    view: Arc<QuoteView>,
    context: Context,
    pool: xone_domain::Pool,
    route: Vec<xone_domain::Pool>,
    result: &Value,
    accounts: Option<xone_execution_preparation::FrozenAccountSnapshot>,
) -> Result<()> {
    if result["ready"] != true {
        return Ok(());
    }
    let key = result["preparationHash"]
        .as_str()
        .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?
        .to_owned();
    let account_bytes = accounts.as_ref().map_or(0, |capture| capture.json_len());
    if account_bytes > 16 * 1024 * 1024 {
        return Err(err("PREPARATION_CAPTURE_LIMIT"));
    }
    let mut cache = api.preparations.lock().map_err(|_| err("CACHE_LOCK"))?;
    cache.retain(|_, p| p.context.deadline_ms > now_ms() && p.view.is_valid());
    let capacity = (api.config.config.api.requests_per_minute as usize).clamp(16, 256);
    while cache.len() >= capacity
        || cache
            .iter()
            .filter(|(id, _)| *id != &key)
            .map(|(_, p)| p.account_bytes)
            .sum::<usize>()
            + account_bytes
            > 32 * 1024 * 1024
    {
        let old = cache.keys().find(|id| *id != &key).cloned();
        if let Some(old) = old {
            cache.remove(&old);
        } else {
            break;
        }
    }
    let previous = cache.get(&key).and_then(|p| p.evidence.clone());
    cache.insert(
        key,
        Prepared {
            view,
            context,
            pool,
            route,
            result: result.clone(),
            evidence: previous,
            accounts: accounts.map(|capture| Arc::new(capture.into_snapshot())),
            account_bytes,
        },
    );
    Ok(())
}
pub(crate) fn selected(api: &Api, id: &str, preparation: &str) -> Result<Prepared> {
    let p = api
        .preparations
        .lock()
        .map_err(|_| err("CACHE_LOCK"))?
        .get(preparation)
        .cloned()
        .ok_or_else(|| err("PREPARATION_NOT_FOUND"))?;
    if p.result["quoteId"] != id {
        return Err(err("PREPARATION_QUOTE_MISMATCH"));
    }
    current(api, &p)?;
    Ok(p)
}
fn current(api: &Api, p: &Prepared) -> Result<()> {
    api.check_view(&p.view)?;
    if now_ms() >= p.context.deadline_ms {
        return Err(err("QUOTE_EXPIRED"));
    }
    if api.replica.view(&p.context.chain_key)?.view_id != p.view.view_id {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    super::solana_valuation::check_publication(&api.config, &p.result["feeValuationPublication"])
}

pub(super) async fn check_current_policy(api: &Api, prepared: &Prepared) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(api.config.config.api.quote_timeout_ms);
    api.check_cached_state_policy(&prepared.view, &prepared.result, deadline)
        .await?;
    current(api, prepared)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VersionedBankProof {
    version: u32,
    snapshot_ref: xone_domain::SnapshotRef,
    source: Value,
    accounts: BTreeMap<String, BankAccountVersion>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BankAccountVersion {
    write_slot: u64,
    write_bank_id: u64,
    write_version: u64,
    account_sha256: String,
}

fn quote_bank_accounts(pool: &xone_domain::Pool) -> Result<BTreeSet<String>> {
    use xone_domain::{meteora, pump, pump_amm, raydium, spl_token_2022};
    let mut keys = BTreeSet::from([
        pool.pool_id.clone(),
        raydium::CLOCK.into(),
        raydium::TOKEN_PROGRAM.into(),
    ]);
    if let Some(state) = &pool.raydium_cpmm {
        keys.extend([
            state.vault0.clone(),
            state.vault1.clone(),
            state.amm_config.clone(),
            state.program_id.clone(),
            state.programdata.clone(),
        ]);
        if state.observation.is_some() {
            keys.insert(raydium::observation_address(&pool.pool_id)?);
        }
    } else if let Some(state) = &pool.raydium_clmm {
        keys.extend([
            state.vault0.clone(),
            state.vault1.clone(),
            state.amm_config.clone(),
            state.observation.clone(),
            state.program_id.clone(),
            state.programdata.clone(),
        ]);
        keys.extend(state.tick_arrays.iter().map(|array| array.address.clone()));
        keys.extend(
            state
                .bitmap_extension
                .iter()
                .map(|bitmap| bitmap.address.clone()),
        );
    } else if let Some(state) = &pool.orca_whirlpool {
        keys.extend([
            state.vault0.clone(),
            state.vault1.clone(),
            state.whirlpools_config.clone(),
            state.program_id.clone(),
            state.programdata.clone(),
        ]);
        keys.extend(state.tick_arrays.iter().map(|array| array.address.clone()));
        if state.adaptive.is_some() {
            keys.insert(state.oracle.clone());
        }
        if let Some(token) = &state.token_2022 {
            keys.extend([spl_token_2022::PROGRAM.into(), token.programdata.clone()]);
        }
    } else if let Some(state) = &pool.meteora {
        let pair = state.pair()?;
        keys.extend([
            meteora::key(&pair, 152),
            meteora::key(&pair, 184),
            meteora::key(&pair, 552),
            meteora::PROGRAM.into(),
            state.programdata.clone(),
        ]);
        keys.extend(state.bin_arrays.iter().map(|array| array.address.clone()));
        keys.extend(
            state
                .bitmap_extension
                .iter()
                .map(|bitmap| bitmap.address.clone()),
        );
        if let Some(token) = &state.token2022 {
            keys.extend([spl_token_2022::PROGRAM.into(), token.programdata.clone()]);
        }
    } else if let Some(state) = &pool.pump {
        let program = if pump_amm::supports_profile(&pool.protocol) {
            pump_amm::PROGRAM
        } else {
            pump::PROGRAM
        };
        keys.extend([
            program.into(),
            state.programdata.clone(),
            pump::FEE_PROGRAM.into(),
            state.fee_programdata.clone(),
        ]);
        keys.extend(state.accounts.iter().map(|account| account.address.clone()));
    } else {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    keys.extend(
        [&pool.token0, &pool.token1]
            .into_iter()
            .filter(|mint| mint.as_str() != pump::NATIVE_SOL)
            .cloned(),
    );
    Ok(keys)
}

struct BankEvidence {
    proof: Value,
    coverage: Value,
}

fn verify_account_versions(
    capture: &xone_execution_preparation::AccountSnapshot,
    required: &BTreeSet<String>,
    accounts: &BTreeMap<String, BankAccountVersion>,
    slot: u64,
    bank_id: u64,
) -> Result<()> {
    let bad = || err("SBF_VERSIONED_BANK_MISMATCH");
    for (key, version) in accounts {
        let account = capture.accounts.get(key).ok_or_else(bad)?;
        let data = account["data"]
            .as_array()
            .filter(|data| data.len() == 2 && data[1] == "base64")
            .and_then(|data| data[0].as_str())
            .ok_or_else(bad)?;
        let digest = hash(&(
            account["owner"].as_str().ok_or_else(bad)?,
            account["lamports"].as_u64().ok_or_else(bad)?,
            account["executable"].as_bool().ok_or_else(bad)?,
            account["rentEpoch"].as_u64().ok_or_else(bad)?,
            data,
        ))?;
        if version.write_slot > slot
            || (version.write_slot == slot && version.write_bank_id != bank_id)
            || version.account_sha256 != digest
        {
            return Err(bad());
        }
    }
    if required.iter().any(|key| !accounts.contains_key(key)) {
        return Err(err("SBF_VERSIONED_BANK_SCOPE_INCOMPLETE"));
    }
    Ok(())
}

fn verify_bank_proof(
    p: &Prepared,
    capture: &xone_execution_preparation::AccountSnapshot,
    source: &Value,
    required: &BTreeSet<String>,
    proof: VersionedBankProof,
) -> Result<BankEvidence> {
    let bad = || err("SBF_VERSIONED_BANK_MISMATCH");
    let bank_id = source["bank_id"].as_u64().ok_or_else(bad)?;
    let block = &p.view.reference.block;
    if proof.version != 1
        || proof.snapshot_ref != p.view.reference
        || proof.source != *source
        || capture.observed_slot != block.number_or_slot
        || p.result["finalizedBlocks"]["accounts"]["slot"].as_u64() != Some(block.number_or_slot)
        || p.result["finalizedBlocks"]["accounts"]["blockhash"].as_str()
            != Some(block.hash.as_str())
    {
        return Err(bad());
    }
    verify_account_versions(
        capture,
        required,
        &proof.accounts,
        block.number_or_slot,
        bank_id,
    )?;
    let attested = proof.accounts.len();
    let proof = json!({"version":proof.version,"snapshotRef":proof.snapshot_ref,
        "source":proof.source,"accounts":proof.accounts});
    let coverage = json!({"authority":"OWNER_VERSIONED_QUOTE_ACCOUNTS",
        "proofHash":hash(&proof)?,"requiredAccountCount":required.len(),
        "attestedAccountCount":attested,"capturedAccountCount":capture.accounts.len()});
    Ok(BankEvidence { proof, coverage })
}

async fn versioned_bank(api: &Api, p: &Prepared) -> Result<Option<BankEvidence>> {
    let Ok(source) = serde_json::from_str::<Value>(&p.view.source) else {
        return Ok(None);
    };
    if source["kind"] != "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK" {
        return Ok(None);
    }
    let capture = p
        .accounts
        .as_ref()
        .ok_or_else(|| err("SBF_CAPTURE_REQUIRED"))?;
    let block = &p.view.reference.block;
    let mut required = quote_bank_accounts(&p.pool)?;
    for pool in p.route.iter().skip(1) {
        required.extend(quote_bank_accounts(pool)?);
    }
    if required
        .iter()
        .any(|key| capture.accounts.get(key).is_none_or(Value::is_null))
    {
        return Err(err("SBF_VERSIONED_BANK_SCOPE_INCOMPLETE"));
    }
    let keys = capture
        .accounts
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(",");
    let remaining = p
        .context
        .deadline_ms
        .checked_sub(now_ms())
        .filter(|time| *time > 0)
        .ok_or_else(|| err("QUOTE_EXPIRED"))?;
    let deadline = tokio::time::Instant::now()
        + Duration::from_millis(remaining.min(api.config.config.api.quote_timeout_ms));
    let response_limit = api.config.config.journal.max_payload_bytes.min(64 << 10);
    for base in &api.config.config.journal.source_urls {
        let Ok(mut url) = reqwest::Url::parse(&format!(
            "{}/internal/chains/{}/execution-bank",
            base.trim_end_matches('/'),
            p.context.chain_key,
        )) else {
            continue;
        };
        url.query_pairs_mut()
            .append_pair("slot", &block.number_or_slot.to_string())
            .append_pair("blockhash", &block.hash)
            .append_pair("keys", &keys);
        let response = match tokio::time::timeout_at(
            deadline,
            api.fetch_raw_limited(
                super::StateEndpoint::Owner(base),
                url.as_str(),
                response_limit,
            ),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error))
                if matches!(
                    error.0.as_str(),
                    "STATE_SOURCE_NETWORK" | "STATE_SOURCE_STATUS"
                ) =>
            {
                continue
            }
            Ok(Err(_)) => return Err(err("SBF_VERSIONED_BANK_MISMATCH")),
            Err(_) => return Err(err("SBF_VERSIONED_BANK_UNAVAILABLE")),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(err("SBF_VERSIONED_BANK_UNAVAILABLE"));
        }
        current(api, p)?;
        let proof =
            serde_json::from_slice(&response).map_err(|_| err("SBF_VERSIONED_BANK_MISMATCH"))?;
        return verify_bank_proof(p, capture, &source, &required, proof).map(Some);
    }
    Err(err("SBF_VERSIONED_BANK_UNAVAILABLE"))
}

pub(super) async fn candidate_execution(
    api: &Api,
    selection: &local_simulation::Selection,
    deadline: Instant,
) -> Result<Value> {
    let engine = api
        .solana_sbf
        .as_ref()
        .filter(|engine| engine.uses_rpc_capture())
        .ok_or_else(|| err("SBF_RUNTIME_NOT_CONFIGURED"))?;
    let context = selection.context();
    let view = selection.view();
    if !has_versioned_bank(view) {
        return Err(err("SOLANA_CANDIDATE_BANK_UNAVAILABLE"));
    }
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == context.chain_key)
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    let mut worker = None;
    let mut pools = Vec::new();
    let (pool, prepared) = if let Some(route) = preparation::candidate_route(selection)? {
        api.check_view(view)?;
        if route
            .legs
            .iter()
            .any(|leg| !engine.available(&leg.pool, &chain.genesis_hash))
        {
            return Err(err("SBF_BANK_NOT_COVERED"));
        }
        worker = engine.prestart_candidate(deadline)?;
        let prepared = preparation::prepare_route(api, &route, deadline).await?;
        pools = route.legs.into_iter().map(|leg| leg.pool).collect();
        let first = pools
            .first()
            .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?;
        (first.clone(), prepared)
    } else {
        preparation::candidate_preparation(api, selection, deadline, |pool| {
            if !engine.available(pool, &chain.genesis_hash) {
                return Err(err("SBF_BANK_NOT_COVERED"));
            }
            worker = engine.prestart_candidate(deadline)?;
            Ok(())
        })
        .await?
    };
    if prepared.result["ready"] != true {
        return Err(err("SOLANA_CANDIDATE_PREPARATION_UNAVAILABLE"));
    }
    let mut result = prepared.result;
    let accounts = prepared
        .accounts
        .ok_or_else(|| err("SBF_CAPTURE_REQUIRED"))?;
    if !engine.available_for_allocation(&pool, &pools, &accounts.genesis_hash) {
        return Err(err("SBF_BANK_NOT_COVERED"));
    }
    let genesis_hash = accounts.genesis_hash.clone();
    let block = &view.reference.block;
    let fee_bank = fee_bank(&result, block)?;
    bind_account_capture(&mut result, Some(&accounts))?;
    let p = Prepared {
        view: view.clone(),
        context: context.clone(),
        pool,
        route: pools,
        result,
        evidence: None,
        accounts: Some(Arc::new(accounts.into_snapshot())),
        account_bytes: 0,
    };
    let bank = versioned_bank(api, &p)
        .await?
        .ok_or_else(|| err("SOLANA_CANDIDATE_BANK_UNAVAILABLE"))?;
    let capture = serde_json::to_value(
        p.accounts
            .as_deref()
            .ok_or_else(|| err("SBF_CAPTURE_REQUIRED"))?,
    )
    .map_err(|_| err("SBF_CAPTURE_BINDING_INVALID"))?;
    let replay = engine
        .simulate_candidate_with_worker(&p.pool, &p.route, context, &p.result, &capture, worker)
        .await?;
    current(api, &p)?;
    if replay["bankSha256"] != fee_bank["accountSnapshotHash"]
        || replay["preparationHash"] != p.result["preparationHash"]
        || replay["planHash"] != p.result["planHash"]
        || replay["quoteViewId"] != view.view_id
        || replay["transactionSha256"] != unsigned_transaction_digest(&p.result)?
    {
        return Err(err("SBF_CAPTURE_BINDING_INVALID"));
    }
    let target_output = match selection {
        local_simulation::Selection::ExactOut(c) => Some(&c.plan.allocation.target_output),
        local_simulation::Selection::ExactIn(_) => None,
    };
    let mut evidence = json!({
        "planHash":p.result["planHash"],"quoteViewId":view.view_id,"snapshotRef":view.reference,"genesisHash":genesis_hash,
        "targetOutput":target_output,
        "caller":context.caller,"recipient":context.recipient,"sellToken":context.sell_token,"buyToken":context.buy_token,
        "feeBank":fee_bank,"quoteBankCoverage":bank.coverage,
        "preparationHash":p.result["preparationHash"],"workerEvidenceHash":replay["evidenceHash"],
        "unsignedTransactionSha256":replay["transactionSha256"],
        "runtimeManifestSha256":replay["runtimeManifestSha256"],"workerHash":replay["workerSha256"],
        "sourceTokenProgram":p.result["sourceTokenProgram"],"destinationTokenProgram":p.result["destinationTokenProgram"],
    });
    if replay["level"] == "RPC_CAPTURE_SBF_INSTRUCTION_REJECTED" {
        evidence["rejection"] = json!({"reason":"SBF_TRANSACTION_FAILED",
            "instruction":replay["failedInstruction"],"nativeError":replay["nativeError"],
            "unitsConsumed":replay["unitsConsumed"],"sourceBankUnchanged":replay["sourceBankUnchanged"]});
        evidence["bindingHash"] = hash(&evidence)?.into();
        return Ok(evidence);
    }
    if replay["level"] == "RPC_CAPTURE_SBF_SETTLEMENT_REJECTED" {
        evidence["rejection"] = json!({
            "reason":"SBF_AMOUNT_MISMATCH","sourceBankUnchanged":replay["sourceBankUnchanged"],
            "observedInput":replay["actualInput"],"observedOutput":replay["actualOutput"],
            "routeMismatch":replay["routeMismatch"],
        });
        evidence["bindingHash"] = hash(&evidence)?.into();
        return Ok(evidence);
    }
    let economics = native_economics::evaluated(
        context,
        &p.result,
        &replay,
        native_economics::Source::CapturedSbf,
    )?;
    evidence["actualInput"] = replay["actualInput"].clone();
    evidence["actualOutput"] = replay["actualOutput"].clone();
    if let Some(accounts) = replay.get("cpmmObservationAccounts") {
        evidence["cpmmObservationAccounts"] = accounts.clone();
    }
    evidence["feeAtoms"] = economics["networkFeeNative"].clone();
    evidence["retainedRentNative"] = economics["retainedRentDepositNative"].clone();
    if !p.route.is_empty() {
        evidence["routeLegs"] = replay["routeLegs"].clone();
        evidence["routePathEnds"] = replay["routePathEnds"].clone();
        evidence["routeAtaCreations"] = replay["routeAtaCreations"].clone();
        evidence["routeIntermediateBalancesReconciled"] =
            replay["routeIntermediateBalancesReconciled"].clone();
    }
    evidence["bindingHash"] = hash(&evidence)?.into();
    Ok(evidence)
}

pub(super) fn verify_candidate_route(
    route: &xone_execution_preparation::SolanaRouteQuote,
    prepared: &Value,
) -> Result<()> {
    let mismatch = || err("SOLANA_CANDIDATE_ROUTE_BINDING");
    let legs = prepared["routeLegs"].as_array().ok_or_else(mismatch)?;
    if prepared["planHash"] != route.plan_hash
        || prepared["quoteViewId"] != route.quote_view_id
        || prepared["snapshotRef"] != json!(route.snapshot)
        || prepared["exactOut"] != route.exact_out
        || prepared["quotedInput"] != route.quoted_input.to_string()
        || prepared["quotedOutput"] != route.quoted_output.to_string()
        || prepared["allocationLimit"] != route.limit.to_string()
        || prepared["routePathEnds"] != json!(route.path_ends)
        || legs.len() != route.legs.len()
    {
        return Err(mismatch());
    }
    let terms = route.instruction_amount_limits().map_err(|_| mismatch())?;
    for (index, ((row, leg), (amount, limit))) in
        legs.iter().zip(&route.legs).zip(terms).enumerate()
    {
        let (sell, buy) = if leg.zero_for_one {
            (&leg.pool.token0, &leg.pool.token1)
        } else {
            (&leg.pool.token1, &leg.pool.token0)
        };
        let two_hop = if route.orca_two_hop_starts.contains(&index) {
            json!("FIRST")
        } else if index > 0 && route.orca_two_hop_starts.contains(&(index - 1)) {
            json!("SECOND")
        } else {
            Value::Null
        };
        if row["poolId"] != leg.pool.pool_id
            || row["protocol"] != leg.pool.protocol
            || row["sellToken"] != *sell
            || row["buyToken"] != *buy
            || row["input"] != leg.input.to_string()
            || row["output"] != leg.output.to_string()
            || row["amount"] != amount.to_string()
            || row["limit"] != limit.to_string()
            || row["orcaTwoHop"] != two_hop
        {
            return Err(mismatch());
        }
    }
    Ok(())
}

fn fee_bank(result: &Value, block: &xone_domain::BlockRef) -> Result<Value> {
    let slot = block.number_or_slot;
    let amounts = &result["costs"];
    for observed in [
        &result["observedSlot"],
        &result["blockhashObservedSlot"],
        &amounts["feeObservedSlot"],
        &amounts["feeMinimumContextSlot"],
    ] {
        let height = observed
            .as_u64()
            .ok_or_else(|| err("SOLANA_CANDIDATE_FEE_BANK_MISMATCH"))?;
        if height > slot {
            return Err(err("SOLANA_CANDIDATE_FEE_BANK_MOVED"));
        }
        if height < slot {
            return Err(err("SOLANA_CANDIDATE_FEE_BANK_MISMATCH"));
        }
    }
    let quote = &result["finalizedBlocks"]["quote"];
    if quote["slot"].as_u64() != Some(slot)
        || quote["blockhash"] != block.hash
        || result["finalizedBlocks"]["accounts"] != *quote
        || result["recentBlockhash"] != block.hash
        || amounts["status"] != "MESSAGE_BOUND_RPC_ESTIMATE"
        || amounts["networkFeeNative"] != result["feeLamports"]
    {
        return Err(err("SOLANA_CANDIDATE_FEE_BANK_MISMATCH"));
    }
    let mut bank = json!({"slot":slot,"blockhash":block.hash,"messageSha256":amounts["messageSha256"],
        "feeResponseHash":amounts["feeResponseHash"],"accountSnapshotHash":amounts["accountSnapshotHash"],
        "networkFeeLamports":amounts["networkFeeNative"]});
    if result.get("computeUnitPriceMicroLamports").is_some() {
        for field in ["computeUnitLimit", "computeUnitPriceMicroLamports", "priorityFeeLamports"] {
            if amounts[field] != result[field] {
                return Err(err("SOLANA_CANDIDATE_FEE_BANK_MISMATCH"));
            }
            bank[field] = result[field].clone();
        }
    }
    Ok(bank)
}

// HTTP simulation and submission must execute the same allocation against
// the same preparation snapshot. Admission, live RPC observations and caching
// belong to the caller, never to this local replay.
async fn replay(
    api: &Api,
    p: &Prepared,
    genesis_hash: &str,
    signed: Option<&str>,
) -> Result<Value> {
    let engine = api
        .solana_sbf
        .as_ref()
        .ok_or_else(|| err("SBF_RUNTIME_NOT_CONFIGURED"))?;
    if !engine.available_for_allocation(&p.pool, &p.route, genesis_hash) {
        return Err(err("SBF_BANK_NOT_COVERED"));
    }
    let capture = if engine.uses_rpc_capture() {
        let captured = p
            .accounts
            .as_ref()
            .ok_or_else(|| err("SBF_CAPTURE_REQUIRED"))?;
        Some(serde_json::to_value(&**captured).map_err(|_| err("SBF_CAPTURE_BINDING_INVALID"))?)
    } else {
        None
    };
    let bank_proof = versioned_bank(api, p).await?;
    if bank_proof.is_some() && capture.is_none() {
        return Err(err("SBF_CAPTURE_REQUIRED"));
    }
    let mut evidence = if !p.route.is_empty() {
        engine
            .simulate_route_captured(
                &p.route,
                &p.context,
                &p.result,
                capture
                    .as_ref()
                    .ok_or_else(|| err("SBF_CAPTURE_REQUIRED"))?,
                signed,
            )
            .await
    } else if let Some(signed) = signed {
        engine
            .simulate_signed(
                &p.pool,
                &p.context.caller,
                &p.context.recipient,
                &p.context.sell_token,
                &p.context.buy_token,
                &p.result,
                capture.as_ref(),
                signed,
            )
            .await
    } else if let Some(value) = &capture {
        engine
            .simulate_captured(
                &p.pool,
                &p.context.caller,
                &p.context.recipient,
                &p.context.sell_token,
                &p.context.buy_token,
                &p.result,
                value,
            )
            .await
    } else {
        engine
            .simulate(
                &p.pool,
                &p.context.caller,
                &p.context.recipient,
                &p.context.sell_token,
                &p.context.buy_token,
                &p.result,
            )
            .await
    }?;
    let cost_source = if engine.uses_rpc_capture() {
        native_economics::Source::CapturedSbf
    } else {
        native_economics::Source::LocalSbf
    };
    let mut costs = native_economics::evaluated(&p.context, &p.result, &evidence, cost_source)?;
    if let Some(bank) = bank_proof {
        evidence["versionedBank"] = bank.proof;
        costs["quoteBankCoverage"] = bank.coverage;
    }
    evidence["costs"] = costs;
    evidence["quoteId"] = p.result["quoteId"].clone();
    let pools = if p.route.is_empty() {
        std::slice::from_ref(&p.pool)
    } else {
        &p.route
    };
    evidence["protocolViewIds"] = json!(p
        .view
        .protocol_bindings(pools.iter().map(|pool| pool.pool_id.as_str()))?);
    evidence
        .as_object_mut()
        .ok_or_else(|| err("SBF_WORKER_RESPONSE"))?
        .remove("evidenceHash");
    Ok(evidence)
}

pub(super) async fn signed_replay(
    api: &Api,
    p: &Prepared,
    genesis_hash: &str,
    wire: &str,
    info: &xone_execution_plan::solana_signed::SignedTransaction,
) -> Result<Value> {
    let replay = replay(api, p, genesis_hash, Some(wire)).await?;
    let unsigned = p
        .evidence
        .as_ref()
        .ok_or_else(|| err("INDEPENDENT_SIMULATION_REQUIRED"))?;
    signed_summary(
        unsigned,
        replay,
        &unsigned_transaction_digest(&p.result)?,
        info,
    )
}

fn signed_summary(
    unsigned: &Value,
    mut replay: Value,
    unsigned_digest: &str,
    info: &xone_execution_plan::solana_signed::SignedTransaction,
) -> Result<Value> {
    let invalid = || err("INDEPENDENT_SIMULATION_REQUIRED");
    if replay["success"] != true
        || replay["signed"] != true
        || replay["submitted"] != false
        || replay["sourceBankUnchanged"] != true
        || replay["independentProductionVerification"] != false
        || replay["walletSignature"] != info.signature
        || replay["transactionSha256"] != info.transaction_sha256
        || replay["costs"]["transactionSha256"] != info.transaction_sha256
        || replay["messageSha256"] != info.message_sha256
        || !replay["postAccounts"].is_array()
        || replay["postAccountsHash"] != hash(&replay["postAccounts"])?
    {
        return Err(invalid());
    }
    // Compare the entire execution including costs, account locks, route
    // reconciliation and versioned bank proofs. Only the envelope may differ.
    let signed_hash = hash(&replay)?;
    let object = replay.as_object_mut().ok_or_else(invalid)?;
    object.remove("walletSignature");
    object.remove("messageSha256");
    replay["signed"] = false.into();
    replay["transactionSha256"] = unsigned_digest.into();
    replay["costs"]["transactionSha256"] = unsigned_digest.into();
    replay["evidenceHash"] = hash(&replay)?.into();
    if &replay != unsigned {
        return Err(invalid());
    }

    let mut summary = json!({
        "modelVersion":"xone-solana-signed-sbf/1",
        "signature":info.signature, "transactionSha256":info.transaction_sha256,
        "messageSha256":info.message_sha256, "preparationHash":unsigned["preparationHash"],
        "unsignedEvidenceHash":unsigned["evidenceHash"], "signedEvidenceHash":signed_hash,
        "bankSha256":unsigned["bankSha256"], "runtimeManifestSha256":unsigned["runtimeManifestSha256"],
        "workerSha256":unsigned["workerSha256"], "postAccountsHash":unsigned["postAccountsHash"],
        "accountSource":unsigned["accountSource"], "actualInput":unsigned["actualInput"],
        "actualOutput":unsigned["actualOutput"], "feeLamports":unsigned["feeLamports"],
        "unitsConsumed":unsigned["unitsConsumed"], "signed":true, "submitted":false,
        "independentProductionVerification":false
    });
    summary["bindingHash"] = hash(&summary)?.into();
    Ok(summary)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SimulationRequest {
    signed_transaction: Option<String>,
}

pub(crate) async fn simulate(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((id, preparation)): Path<(String, String)>,
    body: Bytes,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Simulation)?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let request = if body.is_empty() {
        SimulationRequest::default()
    } else {
        serde_json::from_slice::<Option<SimulationRequest>>(&body)
            .map_err(|_| failure(err("INVALID_SIMULATION_REQUEST")))?
            .unwrap_or_default()
    };
    let p = selected(&api, &id, &preparation).map_err(failure)?;
    check_current_policy(&api, &p).await.map_err(failure)?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == p.context.chain_key)
        .ok_or_else(|| failure(err("UNKNOWN_CHAIN")))?;
    let mut evidence = replay(
        &api,
        &p,
        &chain.genesis_hash,
        request.signed_transaction.as_deref(),
    )
    .await
    .map_err(failure)?;
    if request.signed_transaction.is_some() {
        transaction_lifecycle::genesis(&api, &p.context.chain_key, &p.result, &chain.genesis_hash)
            .await
            .map_err(failure)?;
        let observation = transaction_lifecycle::observe_blockhash(&api, &p)
            .await
            .map_err(failure)?;
        evidence["blockhashValidity"] = json!(observation);
    }
    check_current_policy(&api, &p).await.map_err(failure)?;
    evidence["evidenceHash"] = hash(&evidence).map_err(failure)?.into();
    // Signed simulation evidence is returned to the requester. The unsigned
    // evidence remains the preparation commitment used by wallet submission.
    if request.signed_transaction.is_none() {
        if let Some(cached) = api
            .preparations
            .lock()
            .map_err(|_| failure(err("CACHE_LOCK")))?
            .get_mut(&preparation)
        {
            cached.evidence = Some(evidence.clone());
        }
    }
    Ok(Json(evidence))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xone_execution_preparation::{SolanaRouteLeg, SolanaRouteQuote};

    #[test]
    fn signed_replay_permits_only_the_verified_envelope_to_change() {
        let info = xone_execution_plan::solana_signed::SignedTransaction {
            signature: "wallet".into(),
            transaction_sha256: "wire".into(),
            message_sha256: "message".into(),
            account_keys: vec![],
        };
        let accounts = json!([{"address":"source","lamports":"400"}]);
        let mut unsigned = json!({
            "success":true, "submitted":false, "signed":false, "sourceBankUnchanged":true,
            "independentProductionVerification":false, "preparationHash":"prepared",
            "transactionSha256":"unsigned", "costs":{"transactionSha256":"unsigned"},
            "accountSource":"PREPARATION_RPC_CAPTURE", "bankSha256":"bank",
            "versionedBank":{"slot":20}, "runtimeManifestSha256":"manifest", "workerSha256":"worker",
            "routeLegs":[{"pool":"a"}], "routeIntermediateBalancesReconciled":true,
            "postAccounts":accounts, "postAccountsHash":hash(&accounts).unwrap(),
            "feeLamports":"5000", "actualInput":"1", "actualOutput":"3", "unitsConsumed":42
        });
        let mut signed = unsigned.clone();
        unsigned["evidenceHash"] = hash(&unsigned).unwrap().into();
        signed["signed"] = true.into();
        signed["walletSignature"] = info.signature.clone().into();
        signed["transactionSha256"] = info.transaction_sha256.clone().into();
        signed["costs"]["transactionSha256"] = info.transaction_sha256.clone().into();
        signed["messageSha256"] = info.message_sha256.clone().into();
        let check = |value| signed_summary(&unsigned, value, "unsigned", &info);
        let summary = check(signed.clone()).unwrap();
        assert_eq!(summary["signedEvidenceHash"], hash(&signed).unwrap());
        assert_eq!(summary["unsignedEvidenceHash"], unsigned["evidenceHash"]);
        for key in signed.as_object().unwrap().keys() {
            let mut changed = signed.clone();
            changed.as_object_mut().unwrap().remove(key);
            assert!(check(changed).is_err(), "{key}");
        }
        signed["postAccounts"][0]["lamports"] = "399".into();
        signed["postAccountsHash"] = hash(&signed["postAccounts"]).unwrap().into();
        assert!(check(signed).is_err());
    }

    #[test]
    fn frozen_capture_binds_costs_to_the_exact_accounts_and_preserves_wire_size() {
        let original = xone_execution_preparation::AccountSnapshot {
            schema_version: 1,
            chain_key: "solana:fixture".into(),
            genesis_hash: "fixture".into(),
            observed_slot: 42,
            accounts: [
                ("missing".into(), Value::Null),
                (
                    "pool".into(),
                    json!({"lamports": u64::MAX, "data":["<>&\u{2028}\u{2029}"]}),
                ),
            ]
            .into(),
        };
        let bytes = serde_json::to_vec(&original).unwrap();
        let summary = original.summary().unwrap();
        let frozen = original.freeze().unwrap();
        assert_eq!(serde_json::to_vec(&frozen).unwrap(), bytes);
        assert_eq!(frozen.json_len(), bytes.len());
        let mut result = json!({"costs":{"accountSnapshotHash":frozen.digest()}});
        bind_account_capture(&mut result, Some(&frozen)).unwrap();
        assert_eq!(result["accountSnapshot"], summary);
        let mut changed = frozen.into_snapshot();
        changed.accounts.get_mut("pool").unwrap()["lamports"] = (u64::MAX - 1).into();
        let changed = changed.freeze().unwrap();
        assert_eq!(changed.json_len(), bytes.len());
        assert_eq!(
            bind_account_capture(&mut result, Some(&changed))
                .unwrap_err()
                .0,
            "SBF_CAPTURE_BINDING_INVALID"
        );
    }

    #[test]
    fn candidate_route_fee_binds_each_leg_to_the_selected_allocation() {
        let bank: Value = serde_json::from_str(include_str!(
            "../../../test/contracts/raydium-execution-bank.json"
        ))
        .unwrap();
        let pool: xone_domain::Pool =
            serde_json::from_value(bank["cases"][0]["pool"].clone()).unwrap();
        let mut second = pool.clone();
        second.pool_id = "second".into();
        second.token0 = "destination".into();
        let snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let route = SolanaRouteQuote {
            context: Context {
                chain_key: pool.chain_key.clone(),
                caller: "caller".into(),
                recipient: "recipient".into(),
                sell_token: pool.token0.clone(),
                buy_token: second.token0.clone(),
                slippage_bps: 50,
                deadline_ms: 123,
            },
            plan_hash: "plan".into(),
            quote_view_id: "view".into(),
            snapshot: snapshot.reference,
            exact_out: true,
            limit: 11,
            quoted_input: 10,
            quoted_output: 6,
            legs: vec![
                SolanaRouteLeg {
                    pool: pool.clone(),
                    zero_for_one: true,
                    input: 10,
                    output: 8,
                },
                SolanaRouteLeg {
                    pool: second.clone(),
                    zero_for_one: false,
                    input: 8,
                    output: 6,
                },
            ],
            path_ends: vec![2],
            orca_two_hop_starts: vec![],
        };
        let prepared = json!({"planHash":"plan","quoteViewId":"view","snapshotRef":route.snapshot,
        "exactOut":true,"quotedInput":"10","quotedOutput":"6","allocationLimit":"11","routePathEnds":[2],
        "routeLegs":[
            {"poolId":pool.pool_id,"protocol":pool.protocol,"sellToken":pool.token0,"buyToken":pool.token1,"input":"10","output":"8","amount":"8","limit":"11","orcaTwoHop":null},
            {"poolId":second.pool_id,"protocol":second.protocol,"sellToken":second.token1,"buyToken":second.token0,"input":"8","output":"6","amount":"6","limit":"8","orcaTwoHop":null}
        ]});
        verify_candidate_route(&route, &prepared).unwrap();
        for (field, changed) in [
            ("/routePathEnds", json!([1, 2])),
            ("/routeLegs/1/input", json!("9")),
            ("/routeLegs/1/amount", json!("7")),
            ("/routeLegs/0/limit", json!("12")),
            ("/routeLegs/1/poolId", json!(pool.pool_id)),
            ("/routeLegs/1/sellToken", json!(pool.token0)),
            ("/routeLegs/0/orcaTwoHop", json!("FIRST")),
        ] {
            let mut conflicting = prepared.clone();
            *conflicting.pointer_mut(field).unwrap() = changed;
            assert_eq!(
                verify_candidate_route(&route, &conflicting).unwrap_err().0,
                "SOLANA_CANDIDATE_ROUTE_BINDING",
                "{field}"
            );
        }
    }

    #[test]
    fn candidate_split_rejects_shifted_limits_even_when_the_total_is_unchanged() {
        let snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let pool = snapshot.pools[0].clone();
        let mut second = pool.clone();
        second.pool_id = "second".into();
        for (exact_out, limit, limits, shifted) in [
            (true, 12, [3, 9], [4, 8]),
            (false, 5, [1, 4], [2, 3]),
        ] {
            let route = SolanaRouteQuote {
                context: Context {
                    chain_key: pool.chain_key.clone(),
                    caller: "caller".into(),
                    recipient: "recipient".into(),
                    sell_token: pool.token0.clone(),
                    buy_token: pool.token1.clone(),
                    slippage_bps: 50,
                    deadline_ms: 123,
                },
                plan_hash: "plan".into(),
                quote_view_id: "view".into(),
                snapshot: snapshot.reference.clone(),
                exact_out,
                limit,
                quoted_input: 10,
                quoted_output: 7,
                legs: [(pool.clone(), 3, 2), (second.clone(), 7, 5)]
                    .into_iter()
                    .map(|(pool, input, output)| SolanaRouteLeg {
                        pool,
                        zero_for_one: true,
                        input,
                        output,
                    })
                    .collect(),
                path_ends: vec![1, 2],
                orca_two_hop_starts: vec![],
            };
            let rows: Vec<Value> = route
                .legs
                .iter()
                .zip(limits)
                .map(|(leg, limit)| {
                    let amount = if exact_out { leg.output } else { leg.input };
                    json!({
                        "poolId":leg.pool.pool_id,"protocol":leg.pool.protocol,
                        "sellToken":leg.pool.token0,"buyToken":leg.pool.token1,
                        "input":leg.input.to_string(),"output":leg.output.to_string(),
                        "amount":amount.to_string(),"limit":limit.to_string(),"orcaTwoHop":null,
                    })
                })
                .collect();
            let mut prepared = json!({
                "planHash":"plan","quoteViewId":"view","snapshotRef":route.snapshot,
                "exactOut":exact_out,"quotedInput":"10","quotedOutput":"7",
                "allocationLimit":limit.to_string(),"routePathEnds":[1,2],"routeLegs":rows,
            });
            verify_candidate_route(&route, &prepared).unwrap();
            for (index, limit) in shifted.into_iter().enumerate() {
                prepared["routeLegs"][index]["limit"] = limit.to_string().into();
            }
            assert_eq!(
                verify_candidate_route(&route, &prepared).unwrap_err().0,
                "SOLANA_CANDIDATE_ROUTE_BINDING",
            );
        }
    }

    #[test]
    fn candidate_message_fee_scope_requires_one_finalized_bank() {
        let block = xone_domain::BlockRef {
            chain_key: "solana:test".into(),
            number_or_slot: 42,
            hash: "anchor".into(),
            parent_hash: "parent".into(),
            timestamp_ms: 1_000,
        };
        let anchor = json!({"slot":42,"blockhash":"anchor"});
        let result = json!({"observedSlot":42,"blockhashObservedSlot":42,"recentBlockhash":"anchor","feeLamports":"5000",
            "finalizedBlocks":{"quote":anchor,"accounts":anchor},"costs":{"feeObservedSlot":42,
                "feeMinimumContextSlot":42,"status":"MESSAGE_BOUND_RPC_ESTIMATE","networkFeeNative":"5000",
                "messageSha256":"message","feeResponseHash":"fee","accountSnapshotHash":"capture"}});
        let proof = fee_bank(&result, &block).unwrap();
        assert_eq!(proof["slot"], 42);
        assert_eq!(proof["messageSha256"], "message");
        let mut later = result.clone();
        later["costs"]["feeObservedSlot"] = 43.into();
        assert_eq!(
            fee_bank(&later, &block).unwrap_err().0,
            "SOLANA_CANDIDATE_FEE_BANK_MOVED"
        );
        for (path, value) in [
            ("/costs/feeObservedSlot", json!(41)),
            ("/finalizedBlocks/accounts/blockhash", json!("other")),
            ("/recentBlockhash", json!("other")),
            ("/costs/networkFeeNative", json!("5001")),
        ] {
            let mut bad = result.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert_eq!(
                fee_bank(&bad, &block).unwrap_err().0,
                "SOLANA_CANDIDATE_FEE_BANK_MISMATCH"
            );
        }
    }

    #[test]
    fn pool_attestation_requires_all_quote_accounts_and_rejects_conflicting_bytes() {
        let account = json!({"owner":"owner","lamports":1,"executable":false,
            "rentEpoch":0,"data":["AQ==","base64"]});
        let capture = xone_execution_preparation::AccountSnapshot {
            schema_version: 1,
            chain_key: "solana:localnet".into(),
            genesis_hash: "genesis".into(),
            observed_slot: 5,
            accounts: BTreeMap::from([("pool".into(), account.clone()), ("vault".into(), account)]),
        };
        let version = || BankAccountVersion {
            write_slot: 5,
            write_bank_id: 7,
            write_version: 9,
            account_sha256: hash(&("owner", 1u64, false, 0u64, "AQ==")).unwrap(),
        };
        let required = BTreeSet::from(["pool".into(), "vault".into()]);
        let mut proof = BTreeMap::from([("pool".into(), version())]);
        assert_eq!(
            verify_account_versions(&capture, &required, &proof, 5, 7)
                .unwrap_err()
                .0,
            "SBF_VERSIONED_BANK_SCOPE_INCOMPLETE"
        );
        proof.insert("vault".into(), version());
        verify_account_versions(&capture, &required, &proof, 5, 7).unwrap();
        proof.get_mut("vault").unwrap().account_sha256 = "0".repeat(64);
        assert_eq!(
            verify_account_versions(&capture, &required, &proof, 5, 7)
                .unwrap_err()
                .0,
            "SBF_VERSIONED_BANK_MISMATCH"
        );
    }
}
