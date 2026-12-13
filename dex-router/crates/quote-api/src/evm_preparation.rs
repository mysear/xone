//! QuoteView/cache authorization boundary for explicit EVM RPC preparation.
use super::*;
use xone_execution_plan::{
    bind_v2_exact_out_execution, bind_v2_execution, pancake_v3, ExecutorIdentity,
};
use xone_execution_preparation::evm_rpc::{self, Bound, Request, RpcConfig};
#[cfg(test)]
mod tests;
// Only Router02 has an independent execution worker. The Pancake binding
// and unsigned template share the same cache budget and replacement policy.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum Payload {
    Router(Box<xone_simulation::worker::WorkerPreparation>),
    Pancake { wire: String, binding_hash: String },
}

#[derive(Clone)]
pub(super) struct Prepared {
    pub hash: String,
    pub rpc_hash: String,
    input: Arc<Payload>,
    _budget: Arc<tokio::sync::OwnedSemaphorePermit>,
}
impl Prepared {
    pub(super) fn retain(
        api: &Api,
        hash: String,
        rpc_hash: String,
        input: xone_simulation::worker::WorkerPreparation,
    ) -> Result<Self> {
        Self::store(api, hash, rpc_hash, Payload::Router(Box::new(input)))
    }

    fn store(api: &Api, hash: String, rpc_hash: String, input: Payload) -> Result<Self> {
        let bytes = serde_json::to_vec(&input)
            .map_err(|_| err("HASH_ENCODING"))?
            .len();
        if bytes > 64 * 1024 {
            return Err(err("EVM_PREPARATION_CACHE_LIMIT"));
        }
        let permit = api
            .evm_preparation_budget
            .clone()
            .try_acquire_many_owned(bytes as u32)
            .map_err(|_| err("EVM_PREPARATION_CACHE_LIMIT"))?;
        Ok(Self {
            hash,
            rpc_hash,
            input: Arc::new(input),
            _budget: Arc::new(permit),
        })
    }

    fn unsigned(&self) -> Result<&str> {
        match self.input.as_ref() {
            Payload::Pancake { wire, .. } => Ok(wire),
            Payload::Router(input) => {
                let component = input
                    .component
                    .get("preparation")
                    .unwrap_or(&input.component);
                component["unsigned_transaction"]
                    .as_str()
                    .ok_or_else(|| err("EVM_PREPARATION_UNKNOWN_OR_REPLACED"))
            }
        }
    }

    fn worker_input(&self) -> Result<&xone_simulation::worker::WorkerPreparation> {
        match self.input.as_ref() {
            Payload::Router(input) => Ok(input),
            Payload::Pancake { .. } => Err(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED")),
        }
    }
}
fn current(api: &Api, view: &QuoteView, context: &Context) -> Result<()> {
    api.check_view(view)?;
    if now_ms() / 1000 >= context.deadline_ms / 1000 {
        return Err(err("QUOTE_EXPIRED"));
    }
    if api.replica.view(&context.chain_key)?.view_id != view.view_id {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    Ok(())
}
fn router_identity(declared: &xone_config::EvmPreparationConfig) -> ExecutorIdentity {
    ExecutorIdentity {
        target: declared.router.clone(),
        code_sha256: declared.router_code_sha256.clone(),
        factory: declared.factory.clone(),
        factory_code_sha256: declared.factory_code_sha256.clone(),
        adapter_version: "uniswap-v2-router02/1.1.0-beta.0".into(),
    }
}

pub(super) fn describe_router(api: &Api, pool: &Pool) -> Result<Value> {
    let settings = &api.config.config.api;
    let missing = || err("EVM_PREPARATION_NOT_CONFIGURED");
    let pancake = pool.protocol == pancake_v3::PROFILE;
    let (executor, tokens) = if pancake {
        let config = settings
            .pancake_v3_preparation
            .as_ref()
            .ok_or_else(missing)?;
        (pancake_v3::executor(), &config.token_code_sha256)
    } else {
        let config = settings
            .evm_preparation
            .get(&pool.chain_key)
            .ok_or_else(missing)?;
        (router_identity(config), &config.token_code_sha256)
    };
    let mut meta = json!({
        "executor":executor,"feeNumerator":pool.fee_numerator,
        "tokenCodeSha256":{
            (pool.token0.as_str()):tokens.get(&pool.token0).ok_or_else(missing)?,
            (pool.token1.as_str()):tokens.get(&pool.token1).ok_or_else(missing)?,
        }
    });
    if pancake {
        meta["pancakePoolHash"] = hash(pool)?.into();
        let state = pool.v3.as_ref().ok_or_else(missing)?;
        let fees = state.swap_fees.as_ref().ok_or_else(missing)?;
        let oracle = state.oracle.as_ref().ok_or_else(missing)?;
        let latest = &oracle.latest_observation;
        meta["pancakePoolCodeSha256"] = json!(state.code_sha256);
        // Only commit the getter words observed by pancake_v3_pool, in ABI
        // order per call, without sending the tick ledger to the browser.
        meta["pancakeGetterHash"] = hash(&[
            state.sqrt_price_x96.to_string(),
            state.tick.to_string(),
            oracle.observation_index.to_string(),
            oracle.observation_cardinality.to_string(),
            oracle.observation_cardinality_next.to_string(),
            state.fee_protocol.to_string(),
            "1".to_owned(), // unlocked
            state.liquidity.to_string(),
            fees.protocol_fees0.to_string(),
            fees.protocol_fees1.to_string(),
            fees.fee_growth_global0_x128.to_string(),
            fees.fee_growth_global1_x128.to_string(),
            latest.block_timestamp.to_string(),
            latest.tick_cumulative.clone(),
            latest.seconds_per_liquidity_cumulative_x128.to_string(),
            "1".to_owned(), // initialized
        ])?
        .into();
    }
    Ok(meta)
}

fn config(api: &Api, chain: &str, pancake: bool) -> Result<RpcConfig> {
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == chain)
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    let settings = &api.config.config.api;
    let (executor, token_code_sha256, timeout_ms, max_calls, max_response_bytes) = if pancake {
        let declared = settings
            .pancake_v3_preparation
            .as_ref()
            .filter(|_| chain.key == pancake_v3::CHAIN)
            .ok_or_else(|| err("EVM_PREPARATION_NOT_CONFIGURED"))?;
        (
            pancake_v3::executor(),
            &declared.token_code_sha256,
            declared.timeout_ms,
            declared.max_calls,
            declared.max_response_bytes,
        )
    } else {
        let declared = settings
            .evm_preparation
            .get(&chain.key)
            .ok_or_else(|| err("EVM_PREPARATION_NOT_CONFIGURED"))?;
        (
            router_identity(declared),
            &declared.token_code_sha256,
            declared.timeout_ms,
            declared.max_calls,
            declared.max_response_bytes,
        )
    };
    Ok(RpcConfig {
        url: chain
            .rpc_urls
            .first()
            .ok_or_else(|| err("EVM_PREPARATION_NOT_CONFIGURED"))?
            .clone(),
        chain_key: chain.key.clone(),
        genesis_hash: chain.genesis_hash.clone(),
        executor,
        token_code_sha256: token_code_sha256.clone(),
        timeout_ms,
        max_calls,
        max_response_bytes,
    })
}
pub(super) async fn prepare(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> std::result::Result<Json<Value>, HttpError> {
    let started = Instant::now();
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    let request: Request = serde_json::from_slice(&body)
        .map_err(|_| failure(err("EVM_PREPARATION_REQUEST_INVALID")))?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let selected = preparation::select(&api, &id).map_err(failure)?;
    preparation::check_ordered_quote(&api, &id, &selected).map_err(failure)?;
    current(&api, selected.view(), selected.context()).map_err(failure)?;
    let view = selected.view();
    let context = selected.context();
    let quote = selected.response();
    let (kind, pancake) = match &selected {
        local_simulation::Selection::ExactIn(c) => (
            "EXACT_IN",
            c.plan
                .allocation
                .routes
                .iter()
                .flat_map(|r| &r.path.edges)
                .any(|edge| edge.protocol == pancake_v3::PROFILE),
        ),
        local_simulation::Selection::ExactOut(c) => (
            "EXACT_OUT",
            c.plan
                .allocation
                .routes
                .iter()
                .flat_map(|r| &r.edges)
                .any(|edge| edge.protocol == pancake_v3::PROFILE),
        ),
    };
    let cfg = config(&api, &context.chain_key, pancake).map_err(failure)?;
    let deadline = started + Duration::from_millis(cfg.timeout_ms);
    api.check_cached_state_policy(view, quote, deadline)
        .await
        .map_err(failure)?;
    let allowed = std::slice::from_ref(&cfg.executor.target);
    let (binding, capture) = match &selected {
        local_simulation::Selection::ExactIn(c) if pancake => {
            let bound = pancake_v3::bind_exact_in(&c.plan, &view.pools, &cfg.token_code_sha256)
                .map_err(failure)?;
            (
                bound.public_binding().map_err(failure)?,
                evm_rpc::prepare(&cfg, Bound::PancakeV3(&bound), &view.pools, request).await,
            )
        }
        local_simulation::Selection::ExactOut(c) if pancake => {
            let bound = pancake_v3::bind_exact_out(&c.plan, &view.pools, &cfg.token_code_sha256)
                .map_err(failure)?;
            (
                bound.public_binding().map_err(failure)?,
                evm_rpc::prepare(&cfg, Bound::PancakeV3(&bound), &view.pools, request).await,
            )
        }
        local_simulation::Selection::ExactIn(c) => {
            let bound =
                bind_v2_execution(&c.plan, &view.pools, &cfg.executor, allowed).map_err(failure)?;
            (
                json!(bound),
                evm_rpc::prepare(&cfg, Bound::ExactIn(&bound), &view.pools, request).await,
            )
        }
        local_simulation::Selection::ExactOut(c) => {
            let bound = bind_v2_exact_out_execution(&c.plan, &view.pools, &cfg.executor, allowed)
                .map_err(failure)?;
            (
                json!(bound),
                evm_rpc::prepare(&cfg, Bound::ExactOut(&bound), &view.pools, request).await,
            )
        }
    };
    let capture = capture.map_err(failure)?;
    api.check_cached_state_policy(view, quote, deadline)
        .await
        .map_err(failure)?;
    current(&api, view, context).map_err(failure)?;
    let component = if kind == "EXACT_OUT" && !pancake {
        &capture.result["component"]["preparation"]
    } else {
        &capture.result["component"]
    };
    let limit = if kind == "EXACT_OUT" {
        &quote["maxSellAmount"]
    } else {
        &quote["sellAmount"]
    };
    if component["plan_hash"] != quote["planHash"]
        || component["snapshot_hash"] != hash(&view.reference).map_err(failure)?
        || component["binding_hash"] != binding["binding_hash"]
        || component["required_input"] != *limit
        || component["funding_observation_hash"] != hash(&capture.funding).map_err(failure)?
        || capture.funding.spender != cfg.executor.target
        || quote["refund"] != "0"
        || (component["ready"] == true
            && component["transaction"]["data"] != binding["transaction"]["data"])
    {
        return Err(failure(err("PREPARATION_EVM_OBSERVATION_BINDING")));
    }
    let mut result = json!({"schemaVersion":1,"quoteId":id,"quoteKind":kind,"quoteViewId":view.view_id,
        "snapshotRef":view.reference,"ready":component["ready"],"blockers":component["blockers"],
        "unsignedTransaction":component["unsigned_transaction"],"transaction":component["rpc_transaction"],
        "planHash":quote["planHash"],"executionBindingHash":quote["executionBindingHash"],
        "costsHash":quote["executionBinding"]["costsHash"],"executionAdapterVersion":cfg.executor.adapter_version,
        "bindingHash":component["binding_hash"],"binding":binding,"executorFee":{"amount":"0","recipient":null},
        "fundingObservation":capture.funding,"feeContext":capture.fees,
        "requiredInput":quote["consumedIn"],"inputLimit":limit,"maxNetworkFee":component["max_network_fee"],
        "requiredSigners":component["required_signers"],"component":capture.result["component"],"rpcPreparation":capture.result,
        "rpcObservations":capture.observations,"signed":false,"submitted":false,
        "independentExecutionVerified":false,"chainFeesComplete":false,"productionReady":false});
    let requirement = crate::evm_approval::Requirement {
        token: context.sell_token.clone(),
        owner: context.caller.clone(),
        spender: capture.funding.spender.clone(),
        input: serde_json::from_value(component["required_input"].clone())
            .map_err(|_| failure(err("PREPARATION_EVM_OBSERVATION_BINDING")))?,
    };
    result["callerApproval"] = requirement.disclose(
        Some(&capture.funding.allowance),
        component["binding_hash"]
            .as_str()
            .ok_or_else(|| failure(err("PREPARATION_EVM_OBSERVATION_BINDING")))?,
        "CONFIGURED_RPC_OBSERVATION",
    );
    result["callerApproval"]["scope"] = "CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT".into();
    result["preparationHash"] = hash(&result).map_err(failure)?.into();
    current(&api, view, context).map_err(failure)?;
    let stored = if result["ready"] == true {
        let field = |v: &Value| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| failure(err("PREPARATION_EVM_OBSERVATION_BINDING")))
        };
        let digest = field(&result["preparationHash"])?;
        let rpc_hash = field(&capture.result["rpc_preparation_hash"])?;
        let prepared = if pancake {
            Prepared::store(
                &api,
                digest,
                rpc_hash,
                Payload::Pancake {
                    wire: field(&result["unsignedTransaction"])?,
                    binding_hash: field(&result["bindingHash"])?,
                },
            )
        } else {
            let input = xone_simulation::worker::WorkerPreparation {
                funding: capture.funding,
                fees: capture.fees,
                component: capture.result["component"].clone(),
            };
            Prepared::retain(&api, digest, rpc_hash, input)
        };
        Some(prepared.map_err(failure)?)
    } else {
        None
    };
    if kind == "EXACT_OUT" {
        let mut cache = api
            .exact_out_cache
            .lock()
            .map_err(|_| failure(err("CACHE_LOCK")))?;
        let cached = cache
            .get_mut(&id)
            .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?;
        if component["plan_hash"] != cached.plan.plan_hash || cached.view.view_id != view.view_id {
            return Err(failure(err("QUOTE_STATE_CHANGED")));
        }
        current(&api, &cached.view, &cached.plan.context).map_err(failure)?;
        api.check_quote_prices(&cached.response).map_err(failure)?;
        let old = std::mem::replace(&mut cached.evm_preparation, stored);
        cached.simulation_evidence = None;
        drop(cache);
        drop(old);
    } else {
        let mut cache = api.cache.lock().map_err(|_| failure(err("CACHE_LOCK")))?;
        let cached = cache
            .get_mut(&id)
            .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?;
        if component["plan_hash"] != cached.plan.plan_hash || cached.view.view_id != view.view_id {
            return Err(failure(err("QUOTE_STATE_CHANGED")));
        }
        current(&api, &cached.view, &cached.plan.context).map_err(failure)?;
        api.check_quote_prices(&cached.response).map_err(failure)?;
        let old = std::mem::replace(&mut cached.evm_preparation, stored);
        cached.simulation_evidence = None;
        drop(cache);
        drop(old);
    }
    Ok(Json(result))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VerifyRequest {
    transaction_hash: String,
    signed_transaction: String,
    #[serde(default)]
    persist_binding: bool,
}

fn checked_preparation(api: &Api, id: &str, digest: &str) -> Result<local_simulation::Selection> {
    let selected = preparation::select(api, id)?;
    preparation::check_ordered_quote(api, id, &selected)?;
    current(api, selected.view(), selected.context())?;
    if selected.prepared().is_none_or(|p| p.hash != digest) {
        return Err(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED"));
    }
    Ok(selected)
}

/// Authenticate the external signature against the exact cached wire. Neither
/// the signature nor the signed transaction enters a cache or a node request.
pub(super) async fn verify(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((id, digest)): Path<(String, String)>,
    request: axum::extract::Request,
) -> std::result::Result<Json<Value>, HttpError> {
    api.admit_admin(&headers, crate::Bucket::Quote)?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let settings = &api.config.config.api;
    let deadline = Instant::now() + Duration::from_millis(settings.quote_timeout_ms);
    let invalid = || failure(err("EVM_PREPARATION_REQUEST_INVALID"));
    let body = tokio::time::timeout_at(
        deadline.into(),
        axum::body::to_bytes(request.into_body(), settings.max_body_bytes),
    )
    .await
    .map_err(|_| failure(err("BUDGET_EXHAUSTED")))?
    .map_err(|_| invalid())?;
    // Serde otherwise accepts positional arrays for named structs.
    if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(invalid());
    }
    let request: VerifyRequest = serde_json::from_slice(&body).map_err(|_| invalid())?;
    let selected = checked_preparation(&api, &id, &digest).map_err(failure)?;
    let prepared = selected
        .prepared()
        .ok_or_else(|| failure(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED")))?;
    let caller = &selected.context().caller;
    xone_simulation::op_transaction::authenticate_prepared(
        prepared.unsigned().map_err(failure)?,
        caller,
        &request.transaction_hash,
        &request.signed_transaction,
    )
    .map_err(failure)?;
    let registration = if request.persist_binding {
        let Payload::Pancake { binding_hash, .. } = prepared.input.as_ref() else {
            return Err(invalid());
        };
        let swap = evm_receipt::pancake::registration_swap(
            &request.transaction_hash,
            caller,
            &request.signed_transaction,
        )
        .map_err(|_| invalid())?;
        Some(
            execution_receipts::pancake::Registration::new(
                selected.response(),
                &digest,
                binding_hash,
                swap,
            )
            .map_err(failure)?,
        )
    } else {
        None
    };
    api.check_cached_state_policy(selected.view(), selected.response(), deadline)
        .await
        .map_err(failure)?;
    // Both the head check and waiting for another writer can outlive the
    // quote or its prepared template. Acquire the journal after the last
    // await, then recheck the cache before committing the binding.
    let pending = match registration {
        Some(binding) => Some((
            evm_receipt::pancake::journal(&api).map_err(failure)?,
            binding,
        )),
        None => None,
    };
    let latest = checked_preparation(&api, &id, &digest).map_err(failure)?;
    if latest
        .prepared()
        .is_none_or(|p| !Arc::ptr_eq(&p.input, &prepared.input))
    {
        return Err(failure(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED")));
    }
    if Instant::now() >= deadline {
        return Err(failure(err("BUDGET_EXHAUSTED")));
    }
    let mut response = json!({
        "quoteId":id, "preparationHash":digest, "transactionHash":request.transaction_hash,
        "signer":caller, "signatureVerified":true, "templateMatched":true,
        "submitted":false, "productionReady":false
    });
    if let Some((mut journal, registration)) = pending {
        response["tracking"] = journal
            .register_pancake(&request.transaction_hash, registration)
            .map_err(failure)?;
    }
    Ok(Json(response))
}

/// Explicitly execute the cached RPC-prepared transaction in the configured local bank.
pub(super) async fn simulate(
    State(api): State<Api>,
    headers: HeaderMap,
    Path((id, preparation_hash)): Path<(String, String)>,
    request: axum::extract::Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let started = Instant::now();
    api.admit_admin(&headers, crate::Bucket::Simulation)?;
    let deadline =
        started + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60000));
    let body = tokio::time::timeout_at(
        deadline.into(),
        axum::body::to_bytes(request.into_body(), api.config.config.api.max_body_bytes),
    )
    .await
    .map_err(|_| failure(err("SIMULATION_TIMEOUT")))?
    .map_err(|_| failure(err("INVALID_SIMULATION_REQUEST")))?;
    if !body.is_empty() {
        let value: Value = serde_json::from_slice(&body)
            .map_err(|_| failure(err("INVALID_SIMULATION_REQUEST")))?;
        if !value.is_object() {
            return Err(failure(err("INVALID_SIMULATION_REQUEST")));
        }
        serde_json::from_value::<super::SimulationRequest>(value)
            .map_err(|_| failure(err("INVALID_SIMULATION_REQUEST")))?;
    }
    if !api.has_evm_simulation() {
        return Err(failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")));
    }
    let cached = if api.exact_out_execution(&id).map_err(failure)? {
        local_simulation::Selection::ExactOut(
            api.exact_out_cache
                .lock()
                .map_err(|_| failure(err("CACHE_LOCK")))?
                .get(&id)
                .cloned()
                .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?,
        )
    } else {
        local_simulation::Selection::ExactIn(
            api.cache
                .lock()
                .map_err(|_| failure(err("CACHE_LOCK")))?
                .get(&id)
                .cloned()
                .ok_or_else(|| failure(err("UNKNOWN_QUOTE")))?,
        )
    };
    let backend = api
        .evm_simulation_for(&cached.context().chain_key)
        .cloned()
        .ok_or_else(|| failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")))?;
    if cached.expires() <= now_ms() {
        return Err(failure(err("QUOTE_EXPIRED")));
    }
    current(&api, cached.view(), cached.context()).map_err(failure)?;
    api.check_quote_prices(cached.response()).map_err(failure)?;
    let prepared = cached
        .prepared()
        .filter(|p| p.hash == preparation_hash)
        .cloned()
        .ok_or_else(|| failure(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED")))?;
    let input = prepared.worker_input().map_err(failure)?;
    api.check_cached_state_policy(cached.view(), cached.response(), deadline)
        .await
        .map_err(failure)?;
    api.metrics
        .simulation_started
        .fetch_add(1, Ordering::Relaxed);
    let mut response = match backend
        .execute_prepared(api.config.clone(), cached.clone(), deadline, input.clone())
        .await
    {
        Ok(value) => value,
        Err(error) => {
            if error.code == "SIMULATION_BUSY" {
                api.metrics.simulation_busy.fetch_add(1, Ordering::Relaxed);
            } else {
                api.metrics
                    .simulation_failed
                    .fetch_add(1, Ordering::Relaxed);
            }
            return Err(simulation_failure(error));
        }
    };
    if Instant::now() >= deadline {
        return Err(failure(err("SIMULATION_TIMEOUT")));
    }
    api.check_cached_state_policy(cached.view(), cached.response(), deadline)
        .await
        .map_err(failure)?;
    current(&api, cached.view(), cached.context()).map_err(failure)?;
    api.check_quote_prices(cached.response()).map_err(failure)?;
    response["apiPreparationHash"] = prepared.hash.into();
    response["rpcPreparationHash"] = prepared.rpc_hash.into();
    match cached {
        local_simulation::Selection::ExactIn(c) => publish_simulation(&api, &id, &c, response),
        local_simulation::Selection::ExactOut(c) => {
            publish_exact_out_simulation(&api, &id, &c, response)
        }
    }
}
