//! QuoteView/cache authorization boundary for explicit EVM RPC preparation.
use super::*;
use xone_execution_plan::{
    bind_v2_exact_out_execution, bind_v2_execution, pancake_v3, ExecutorIdentity,
};
use xone_execution_preparation::evm_rpc::{self, Bound, Request, RpcConfig};
use xone_simulation::worker::WorkerPreparation;
use xone_simulation::evm_fixture::FixtureAccount;
#[cfg(test)]
mod tests;
// Keep the RPC block commitment with the exact funding, fees and template
// whose hash the user reviewed. Charge both to the same cache reservation.
#[derive(serde::Serialize)]
#[cfg_attr(test, derive(Clone))]
struct Payload {
    input: WorkerPreparation,
    pancake_state_root: Option<String>,
    // Account images are bounded and charged separately from the 64 KiB input.
    #[serde(skip)]
    pancake_code: Option<Vec<FixtureAccount>>,
}

fn prepared_contracts(
    bound: &pancake_v3::BoundSwap<'_>,
    observations: &[evm_rpc::RpcObservation],
) -> Result<Vec<FixtureAccount>> {
    use sha2::{Digest, Sha256};
    let bad = || err("PREPARATION_EVM_OBSERVATION_BINDING");
    let pool = bound.pool();
    let executor = bound.executor();
    let pins = bound.token_code_sha256();
    let contracts = [
        (&executor.target, &executor.code_sha256),
        (&executor.factory, &executor.factory_code_sha256),
        (&pool.pool_id, &pool.v3.as_ref().ok_or_else(bad)?.code_sha256),
        (&pool.token0, pins.get(&pool.token0).ok_or_else(bad)?),
        (&pool.token1, pins.get(&pool.token1).ok_or_else(bad)?),
    ];
    let selector = json!({"blockHash":bound.snapshot().block.hash, "requireCanonical":true});
    contracts.into_iter().map(|(address, pin)| {
        let params = json!([address, selector]);
        let mut matches = observations.iter().filter(|o| o.method == "eth_getCode" && o.params == params);
        let code = matches.next().and_then(|o| o.result.as_str()).ok_or_else(bad)?;
        let raw = code.strip_prefix("0x").filter(|s| !s.is_empty() && s.len() <= 2 * 24576)
            .and_then(|s| hex::decode(s).ok()).ok_or_else(bad)?;
        if matches.next().is_some() || hex::encode(Sha256::digest(&raw)) != *pin {
            return Err(bad());
        }
        Ok(FixtureAccount {
            address: address.clone(), exists: true, balance: xone_domain::Amount::zero(),
            nonce: 0, code: code.to_owned(), storage: Vec::new(),
        })
    }).collect()
}

#[derive(Clone)]
pub(super) struct Prepared {
    pub hash: String,
    pub rpc_hash: String,
    review_hash: Option<Arc<str>>,
    review_confirmed: bool,
    input: Arc<Payload>,
    _budget: Arc<tokio::sync::OwnedSemaphorePermit>,
}
impl Prepared {
    pub(super) fn retain(
        api: &Api,
        hash: String,
        rpc_hash: String,
        input: WorkerPreparation,
    ) -> Result<Self> {
        Self::store(
            api,
            hash,
            rpc_hash,
            Payload {
                input,
                pancake_state_root: None,
                pancake_code: None,
            },
        )
    }

    fn store(api: &Api, hash: String, rpc_hash: String, input: Payload) -> Result<Self> {
        let bytes = serde_json::to_vec(&input)
            .map_err(|_| err("HASH_ENCODING"))?
            .len();
        if bytes > 64 * 1024 {
            return Err(err("EVM_PREPARATION_CACHE_LIMIT"));
        }
        let code_bytes = if let Some(accounts) = &input.pancake_code {
            let size = serde_json::to_vec(accounts).map_err(|_| err("HASH_ENCODING"))?.len();
            if size > 512 * 1024 {
                return Err(err("EVM_PREPARATION_CACHE_LIMIT"));
            }
            size
        } else {
            0
        };
        let permit = api
            .evm_preparation_budget
            .clone()
            .try_acquire_many_owned((bytes + code_bytes) as u32)
            .map_err(|_| err("EVM_PREPARATION_CACHE_LIMIT"))?;
        Ok(Self {
            hash,
            rpc_hash,
            review_hash: None,
            review_confirmed: false,
            input: Arc::new(input),
            _budget: Arc::new(permit),
        })
    }

    fn unsigned(&self) -> Result<&str> {
        let component = &self.worker_input().component;
        component.get("preparation").unwrap_or(component)["unsigned_transaction"]
            .as_str()
            .ok_or_else(|| err("EVM_PREPARATION_UNKNOWN_OR_REPLACED"))
    }

    fn worker_input(&self) -> &WorkerPreparation {
        &self.input.input
    }

    pub(super) fn same_entry(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.input, &other.input)
    }

    // Called under the quote cache lock after both the instance and the
    // execution evidence have passed publication checks. A less complete
    // prepared simulation supersedes the previous review, too.
    pub(super) fn record_review(&mut self, response: &Value) {
        if self.input.pancake_state_root.is_some() && response.get("apiPreparationHash").is_some() {
            self.review_hash = response["simulationReviewHash"].as_str().map(Arc::from);
            self.review_confirmed = false;
        }
    }

    fn check_review(&self, requested: &str, previous: Option<&Self>) -> Result<()> {
        if self.review_hash.as_deref() != Some(requested)
            || previous.is_some_and(|prior| !matches!(
                (&prior.review_hash, &self.review_hash),
                (Some(a), Some(b)) if Arc::ptr_eq(a, b)
            ))
        {
            return Err(err("EVM_PREPARATION_REVIEW_MISMATCH"));
        }
        Ok(())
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
    let (binding, capture, pancake_bound) = match &selected {
        local_simulation::Selection::ExactIn(c) if pancake => {
            let bound = pancake_v3::bind_exact_in(&c.plan, &view.pools, &cfg.token_code_sha256)
                .map_err(failure)?;
            (
                bound.public_binding().map_err(failure)?,
                evm_rpc::prepare(&cfg, Bound::PancakeV3(&bound), &view.pools, request).await,
                Some(bound),
            )
        }
        local_simulation::Selection::ExactOut(c) if pancake => {
            let bound = pancake_v3::bind_exact_out(&c.plan, &view.pools, &cfg.token_code_sha256)
                .map_err(failure)?;
            (
                bound.public_binding().map_err(failure)?,
                evm_rpc::prepare(&cfg, Bound::PancakeV3(&bound), &view.pools, request).await,
                Some(bound),
            )
        }
        local_simulation::Selection::ExactIn(c) => {
            let bound =
                bind_v2_execution(&c.plan, &view.pools, &cfg.executor, allowed).map_err(failure)?;
            (
                json!(bound),
                evm_rpc::prepare(&cfg, Bound::ExactIn(&bound), &view.pools, request).await,
                None,
            )
        }
        local_simulation::Selection::ExactOut(c) => {
            let bound = bind_v2_exact_out_execution(&c.plan, &view.pools, &cfg.executor, allowed)
                .map_err(failure)?;
            (
                json!(bound),
                evm_rpc::prepare(&cfg, Bound::ExactOut(&bound), &view.pools, request).await,
                None,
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
        let input = WorkerPreparation {
            funding: capture.funding,
            fees: capture.fees,
            component: capture.result["component"].clone(),
        };
        let prepared = if let Some(bound) = pancake_bound {
            let use_prepared_code = api.pancake_rpc.is_some() || api.evm_simulation_for(pancake_v3::CHAIN)
                .is_some_and(|backend| backend.requires_pancake_prepared_code());
            let pancake_code = use_prepared_code
                .then(|| prepared_contracts(&bound, &capture.observations))
                .transpose().map_err(failure)?;
            let anchor = capture
                .observations
                .iter()
                .find(|row| {
                    row.method == "eth_getBlockByNumber"
                        && row.result["hash"] == view.reference.block.hash
                })
                .ok_or_else(|| failure(err("PREPARATION_EVM_OBSERVATION_BINDING")))?;
            Prepared::store(
                &api,
                digest,
                rpc_hash,
                Payload {
                    input,
                    pancake_state_root: Some(field(&anchor.result["stateRoot"])?),
                    pancake_code,
                },
            )
        } else {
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
    #[serde(default, deserialize_with = "review_digest")]
    simulation_review_hash: Option<String>,
}

// Omission preserves the manual signature path. Null is not an opt-out.
pub(super) fn review_digest<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error> {
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    if !valid_review_digest(&value) {
        return Err(serde::de::Error::custom("invalid simulation review hash"));
    }
    Ok(Some(value))
}

fn valid_review_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReviewRequest {
    simulation_review_hash: String,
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

/// Recheck the exact simulation selected for wallet review. This endpoint
/// neither accepts a signature nor grants permission to send a transaction.
pub(super) async fn review(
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
    let body: ReviewRequest = read_preparation_request(request, deadline, settings.max_body_bytes).await?;
    let review = body.simulation_review_hash;
    if !valid_review_digest(&review) {
        return Err(failure(err("EVM_PREPARATION_REQUEST_INVALID")));
    }
    let checked = || {
        let selected = checked_preparation(&api, &id, &digest).map_err(failure)?;
        if selected.prepared().and_then(|p| p.review_hash.as_deref()) != Some(review.as_str()) {
            return Err(failure(err("EVM_PREPARATION_REVIEW_MISMATCH")));
        }
        Ok(selected)
    };
    let selected = checked()?;
    api.check_cached_state_policy(selected.view(), selected.response(), deadline)
        .await
        .map_err(failure)?;
    // A policy HEAD read can outlive the quote or a concurrent re-preparation
    // with identical bytes and a fresh cache entry.
    let latest = checked()?;
    if !matches!((selected.prepared(), latest.prepared()), (Some(a), Some(b)) if a.same_entry(b)) {
        return Err(failure(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED")));
    }
    // Mark the actual cache entry, not the selection clone. Republishing
    // identical simulation bytes creates a fresh, unconfirmed generation.
    let confirm = |entry: Option<&mut Prepared>| -> Result<()> {
        let Some((entry, prior)) = entry.zip(selected.prepared()) else {
            return Err(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED"));
        };
        if !entry.same_entry(prior) {
            return Err(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED"));
        }
        entry.check_review(&review, Some(prior))?;
        current(&api, selected.view(), selected.context())?;
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        entry.review_confirmed = true;
        Ok(())
    };
    match &selected {
        local_simulation::Selection::ExactIn(_) => {
            let mut cache = api.cache.lock().map_err(|_| failure(err("CACHE_LOCK")))?;
            confirm(cache.get_mut(&id).and_then(|c| c.evm_preparation.as_mut()))
        }
        local_simulation::Selection::ExactOut(_) => {
            let mut cache = api.exact_out_cache.lock().map_err(|_| failure(err("CACHE_LOCK")))?;
            confirm(cache.get_mut(&id).and_then(|c| c.evm_preparation.as_mut()))
        }
    }.map_err(failure)?;
    Ok(Json(json!({
        "quoteId":id, "apiPreparationHash":digest, "simulationReviewHash":review,
        "productionReady":false, "submitted":false
    })))
}

async fn read_preparation_request<T: serde::de::DeserializeOwned>(
    request: axum::extract::Request,
    deadline: Instant,
    max_body_bytes: usize,
) -> std::result::Result<T, HttpError> {
    let invalid = || failure(err("EVM_PREPARATION_REQUEST_INVALID"));
    let body = tokio::time::timeout_at(
        deadline.into(),
        axum::body::to_bytes(request.into_body(), max_body_bytes),
    )
    .await
    .map_err(|_| failure(err("BUDGET_EXHAUSTED")))?
    .map_err(|_| invalid())?;
    // Serde otherwise accepts positional arrays for named structs.
    if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(invalid());
    }
    serde_json::from_slice(&body).map_err(|_| invalid())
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
    let request: VerifyRequest = read_preparation_request(request, deadline, settings.max_body_bytes).await?;
    let selected = checked_preparation(&api, &id, &digest).map_err(failure)?;
    let prepared = selected
        .prepared()
        .ok_or_else(|| failure(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED")))?;
    let review = request.simulation_review_hash.as_deref();
    if let Some(digest) = review {
        prepared.check_review(digest, None).map_err(failure)?;
        if !prepared.review_confirmed {
            return Err(failure(err("EVM_PREPARATION_REVIEW_MISMATCH")));
        }
    }
    let caller = &selected.context().caller;
    xone_simulation::op_transaction::authenticate_prepared(
        prepared.unsigned().map_err(failure)?,
        caller,
        &request.transaction_hash,
        &request.signed_transaction,
    )
    .map_err(failure)?;
    let registration = if request.persist_binding {
        let invalid = || failure(err("EVM_PREPARATION_REQUEST_INVALID"));
        if prepared.input.pancake_state_root.is_none() {
            return Err(invalid());
        }
        let binding_hash = prepared.worker_input().component["binding_hash"]
            .as_str()
            .ok_or_else(invalid)?;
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
                review,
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
    let current_prepared = latest.prepared().filter(|p| p.same_entry(prepared))
        .ok_or_else(|| failure(err("EVM_PREPARATION_UNKNOWN_OR_REPLACED")))?;
    if let Some(digest) = review {
        current_prepared.check_review(digest, Some(prepared)).map_err(failure)?;
    }
    if Instant::now() >= deadline {
        return Err(failure(err("BUDGET_EXHAUSTED")));
    }
    let mut response = json!({
        "quoteId":id, "preparationHash":digest, "transactionHash":request.transaction_hash,
        "signer":caller, "signatureVerified":true, "templateMatched":true,
        "submitted":false, "productionReady":false
    });
    if let Some(digest) = review {
        response["simulationReviewHash"] = digest.into();
    }
    if let Some((mut journal, registration)) = pending {
        response["tracking"] = journal
            .register_pancake(&request.transaction_hash, registration)
            .map_err(failure)?;
    }
    Ok(Json(response))
}

// The child supplies its own receipt and hashes. In addition to checking
// their internal consistency, compare the result to the parent's RPC funding
// observation, exact unsigned bytes and the amounts from the cached quote.
fn check_prepared_outcome(
    input: &WorkerPreparation,
    quote: &Value,
    response: &mut Value,
    pancake: bool,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    let bad = || err("SIMULATION_WORKER_PROTOCOL");
    let exact_out = quote["kind"] == "EXACT_OUT";
    let component = if exact_out && !pancake {
        &input.component["preparation"]
    } else {
        &input.component
    };
    let envelope = component["unsigned_transaction"]
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .ok_or_else(bad)?;
    let wire_hash = hex::encode(Sha256::digest(hex::decode(envelope).map_err(|_| bad())?));
    let replay = &response["preparedExecution"];
    let out = &response["outcome"];
    let amount = |v: &Value| serde_json::from_value::<Amount>(v.clone()).map_err(|_| bad());
    // A valid Router02 simulation can report a revert, a halt or an execution
    // whose transfers do not match the quote. Reconcile the measured deltas
    // even then, without discarding the worker's diagnostic fee evidence.
    let success = response["verification"]["success"].as_bool().ok_or_else(bad)?;
    let debit = amount(&out["actual_input_consumed"])?;
    let credit = amount(&out["actual_buy_amount"])?;
    let limit = amount(&component["required_input"])?;
    let balances = &out["balances"];
    if response["bindingHash"] != component["binding_hash"]
        || response["quoteKind"] != quote["kind"]
        || replay["unsigned_transaction_hash"] != wire_hash
        || (pancake && !success)
        || (success && (out["actual_input_consumed"] != quote["consumedIn"]
            || out["actual_buy_amount"] != quote["grossBuyAmount"]))
        || out["refund"] != "0"
        || out["native_fees"]["caller_before"] != json!(input.funding.native_balance)
        || balances["caller_sell_before"] != json!(input.funding.token_balance)
        || amount(&balances["caller_sell_after"])?.0 + &debit.0 != input.funding.token_balance.0
        || amount(&balances["recipient_buy_before"])?.0 + &credit.0
            != amount(&balances["recipient_buy_after"])?.0
        || (exact_out && amount(&out["unused_input_budget"])?.0 + &debit.0 != limit.0)
        || (!exact_out && (!out["unused_input_budget"].is_null()
            || quote["consumedIn"] != component["required_input"]))
    {
        return Err(bad());
    }
    if pancake {
        let returned = if exact_out { &debit } else { &credit };
        if out["execution"]["output"] != format!("0x{}", hex::encode(returned.to_be_bytes()?))
            || response["costs"]["callerApproval"]["observedAllowance"]
                != json!(input.funding.allowance)
        {
            return Err(bad());
        }
        return Ok(());
    }

    if out["matches_plan"] != success {
        return Err(bad());
    }
    match out["execution"]["status"].as_str() {
        Some("SUCCESS") => {
            if success {
                check_router_output(quote, out, &debit, &credit)?;
            }
        }
        // Reverted or halted calls retain gas charges, but no token transfers.
        Some("REVERT" | "HALT")
            if !success && debit == Amount::zero() && credit == Amount::zero() => {}
        _ => return Err(bad()),
    }
    let funding = &input.funding;
    let requirement = crate::evm_approval::Requirement {
        token: funding.sell_token.clone(),
        owner: funding.caller.clone(),
        spender: funding.spender.clone(),
        input: limit,
    };
    let allowance = requirement
        .observed_allowance(out, "caller_allowance_before")
        .map_err(|_| bad())?;
    let binding = component["binding_hash"].as_str().ok_or_else(bad)?;
    let tx = &response["transaction"];
    if allowance != funding.allowance
        || allowance < requirement.input
        || funding.token_balance < requirement.input
        || (exact_out && component["required_input"] != quote["maxSellAmount"])
        || tx["chain_key"] != quote["chainKey"]
        || ["from", "to", "data", "value"]
            .iter()
            .any(|key| tx[*key] != component["transaction"][*key])
        || response["transactionContext"] != json!(input.transaction_context())
        || !response["costs"].is_object()
    {
        return Err(bad());
    }
    // The generic V2 worker discloses only the quoted debit. This preparation
    // has a pinned allowance probe and must cover the complete encoded limit.
    let mut approval = requirement.disclose(Some(&allowance), binding, "PROVIDED_LOCAL_STATE");
    approval["scope"] = "CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT".into();
    response["costs"]["callerApproval"] = approval;
    response["costs"]["approvalNative"] = "0".into();
    Ok(())
}

// Router02 returns an ABI uint256[] containing the input, each hop's
// result and the final credit. ExactOut also pins every intermediate.
fn check_router_output(quote: &Value, out: &Value, debit: &Amount, credit: &Amount) -> Result<()> {
    let bad = || err("SIMULATION_WORKER_PROTOCOL");
    let exact_out = quote["kind"] == "EXACT_OUT";
    let route = &quote["routes"][0];
    let path = route.get("path").unwrap_or(route);
    let hops = path["edges"]
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or_else(bad)?
        .len();
    let classification = if hops == 1 { "ABI_UINT256_ARRAY_2" } else { "OPAQUE" };
    if out["execution"]["return_classification"] != classification
        || (exact_out && route["amounts"].as_array().map(Vec::len) != Some(hops + 1))
    {
        return Err(bad());
    }
    let mut words = out["execution"]["output"]
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .filter(|s| s.len() == (hops + 3) * 64)
        .ok_or_else(bad)?
        .as_bytes()
        .chunks_exact(64);
    if words.next() != Some(format!("{:064x}", 32).as_bytes())
        || words.next() != Some(format!("{:064x}", hops + 1).as_bytes())
    {
        return Err(bad());
    }
    for (i, word) in words.enumerate() {
        let value = Amount::from_be_bytes(&hex::decode(word).map_err(|_| bad())?)
            .map_err(|_| bad())?;
        if value == Amount::zero()
            || (i == 0 && &value != debit)
            || (i == hops && &value != credit)
            || (exact_out && json!(value) != route["amounts"][i])
        {
            return Err(bad());
        }
    }
    Ok(())
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct PreparedSimulationRequest {
    #[serde(default)]
    check_pancake_source_state: bool,
    #[serde(default)]
    check_pancake_source_header: bool,
    #[serde(default)]
    refresh_pancake_source_state: bool,
    #[serde(default)]
    refresh_pancake_block_context: bool,
    #[serde(default)]
    discover_pancake_storage: bool,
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
    let options = if body.is_empty() {
        PreparedSimulationRequest::default()
    } else {
        // Struct deserialization also accepts positional arrays. Require an
        // object and decode it directly so duplicate flags are rejected.
        if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(failure(err("INVALID_SIMULATION_REQUEST")));
        }
        serde_json::from_slice::<PreparedSimulationRequest>(&body)
            .map_err(|_| failure(err("INVALID_SIMULATION_REQUEST")))?
    };
    if (options.check_pancake_source_header && !options.check_pancake_source_state)
        || (options.refresh_pancake_source_state && !options.check_pancake_source_header)
        || (options.refresh_pancake_block_context && !options.refresh_pancake_source_state)
        || (options.discover_pancake_storage && !options.refresh_pancake_block_context)
    {
        return Err(failure(err("INVALID_SIMULATION_REQUEST")));
    }
    if !api.has_evm_simulation() && api.pancake_rpc.is_none() {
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
    let chain = &cached.context().chain_key;
    let rpc = api.pancake_rpc.as_ref().filter(|_| chain == pancake_v3::CHAIN);
    let mut backend = api.evm_simulation_for(chain).cloned();
    if backend.is_none() && rpc.is_none() {
        return Err(failure(err("INDEPENDENT_SIMULATION_UNAVAILABLE")));
    }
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
    let input = prepared.worker_input();
    let use_prepared_code = rpc.is_some()
        || backend.as_ref().is_some_and(|b| b.requires_pancake_prepared_code());
    if use_prepared_code && !options.discover_pancake_storage {
        return Err(failure(err("INVALID_SIMULATION_REQUEST")));
    }
    if options.check_pancake_source_state && prepared.input.pancake_state_root.is_none() {
        return Err(failure(err("INVALID_SIMULATION_REQUEST")));
    }
    if let Some(root) = &prepared.input.pancake_state_root {
        // Revalidate the policy and execution commitments before spending
        // a worker slot, even when the preparation digest still matches.
        preparation::check_ordered_quote(&api, &id, &cached).map_err(failure)?;
        if let Some(local) = &backend {
            let anchor = &local.fixture().state_anchor;
            if (!options.refresh_pancake_source_state && anchor.state_root.as_ref() != Some(root))
                || (!options.refresh_pancake_block_context
                    && anchor.base_fee_per_gas.as_ref() != Some(&input.funding.base_fee_per_gas))
            {
                return Err(failure(err("SIMULATION_ANCHOR_MISMATCH")));
            }
        }
    }
    api.check_cached_state_policy(cached.view(), cached.response(), deadline)
        .await
        .map_err(failure)?;
    let proofs = if options.check_pancake_source_state {
        if backend.as_ref().is_some_and(|b| {
            !b.uses_pancake_router()
                || (!options.refresh_pancake_block_context
                    && !b.matches_snapshot(&cached.view().reference, pancake_v3::GENESIS))
        }) {
            return Err(failure(err("SIMULATION_ANCHOR_MISMATCH")));
        }
        let config = api
            .config
            .config
            .api
            .pancake_v3_preparation
            .as_ref()
            .ok_or_else(|| failure(err("EVM_PREPARATION_NOT_CONFIGURED")))?;
        let proof_deadline =
            deadline.min(Instant::now() + Duration::from_millis(config.timeout_ms));
        let permit = api
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure(err("RATE_LIMITED")))?;
        let timeout = || {
            simulation_failure(local_simulation::Failure::new(
                "SIMULATION_TIMEOUT",
                "pancake_source_state",
            ))
        };
        let refresh_root = prepared
            .input
            .pancake_state_root
            .as_deref()
            .filter(|_| options.refresh_pancake_source_state);
        let bound = if options.discover_pancake_storage {
            let pools = &cached.view().pools;
            let pins = &config.token_code_sha256;
            let bound = match &cached {
                local_simulation::Selection::ExactIn(c) => pancake_v3::bind_exact_in(&c.plan, pools, pins),
                local_simulation::Selection::ExactOut(c) => pancake_v3::bind_exact_out(&c.plan, pools, pins),
            }.map_err(failure)?;
            if (!use_prepared_code && !backend.as_ref().is_some_and(|b| b.covers_pancake_pool(bound.pool(), pins)))
                || input.component["binding_hash"] != bound.binding_hash()
                || input.component["transaction"]["data"] != bound.transaction().data
            {
                return Err(failure(err("SIMULATION_ANCHOR_MISMATCH")));
            }
            Some(bound)
        } else {
            None
        };
        // No block or transaction context is needed before fetching H and H+1.
        // Existing configured contract images never fall back to prepared code.
        let source = if use_prepared_code {
            let contracts = prepared.input.pancake_code.as_deref()
                .ok_or_else(|| failure(err("SIMULATION_ANCHOR_MISMATCH")))?;
            evm_receipt::ProofSource::Prepared(contracts)
        } else {
            let local = backend.as_ref().ok_or_else(|| failure(err("SIMULATION_ANCHOR_MISMATCH")))?;
            evm_receipt::ProofSource::Template(local.fixture())
        };
        let (mut proof, refreshed) = tokio::time::timeout_at(
            proof_deadline.into(),
            evm_receipt::verify_pancake_accounts(
                &api,
                source,
                options.check_pancake_source_header,
                refresh_root,
                options.refresh_pancake_block_context.then_some((
                    &cached.view().reference.block,
                    &input.funding.base_fee_per_gas,
                )),
                bound.as_ref().map(|swap| (swap, input.fees.gas_limit)),
            ),
        )
        .await
        .map_err(|_| timeout())?
        .map_err(failure)?;
        if let Some(fixture) = refreshed {
            let caller = cached.context().caller.clone();
            if !fixture.accounts.iter().any(|account| {
                account.address == caller
                    && account.exists
                    && account.nonce == input.funding.pending_nonce
                    && account.nonce == input.fees.nonce
                    && account.balance == input.funding.native_balance
            }) {
                return Err(failure(err("EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH")));
            }
            // Keep the capacity reservation while building the private image,
            // including if the HTTP request times out during that work.
            let context = use_prepared_code.then(|| input.transaction_context());
            let rpc = rpc.cloned();
            let config = api.config.clone();
            let build = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                match (rpc, backend, context) {
                    (Some(profile), None, Some(tx)) => profile.materialize(&config, fixture, tx),
                    (None, Some(local), tx) => local.with_verified_input(fixture, &caller, tx),
                    _ => Err(err("SIMULATION_ANCHOR_MISMATCH")),
                }
            });
            backend = Some(tokio::time::timeout_at(proof_deadline.into(), build)
                .await
                .map_err(|_| timeout())?
                .map_err(|_| failure(err("SIMULATION_FAILED")))?
                .map_err(failure)?);
        }
        if Instant::now() >= proof_deadline {
            return Err(timeout());
        }
        // The RPC round trip may outlive a preparation or its view.
        current(&api, cached.view(), cached.context()).map_err(failure)?;
        let selected = preparation::select(&api, &id).map_err(failure)?;
        if selected.prepared().is_none_or(|p| !p.same_entry(&prepared)) {
            return Err(failure(err("EVM_PREPARATION_REPLACED")));
        }
        if use_prepared_code {
            proof["preparedCode"] = json!({
                "scope":"PREPARATION_RPC_CODE", "contracts":5,
                "preparationHash":prepared.hash,
            });
        }
        Some(proof)
    } else {
        None
    };
    let backend = backend.ok_or_else(|| failure(err("SIMULATION_ANCHOR_MISMATCH")))?;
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
    let pancake = prepared.input.pancake_state_root.is_some();
    check_prepared_outcome(prepared.worker_input(), cached.response(), &mut response, pancake)
        .map_err(failure)?;
    if pancake {
        response["productionReady"] = false.into();
        response["independentExecutionVerified"] = false.into();
    }
    if Instant::now() >= deadline {
        return Err(failure(err("SIMULATION_TIMEOUT")));
    }
    response["apiPreparationHash"] = prepared.hash.into();
    response["rpcPreparationHash"] = prepared.rpc_hash.into();
    if let Some(proofs) = proofs {
        if options.refresh_pancake_block_context && proofs["executionContext"].is_object() {
            response["simulationReviewHash"] = hash(&json!({
                "quoteId":id, "apiPreparationHash":response["apiPreparationHash"],
                "commitmentHash":response["preparedExecution"]["commitment_hash"],
                "bundleHash":response["bundleHash"], "workerHash":response["workerHash"],
                "sourceAccountProofs":proofs,
            })).map_err(failure)?.into();
        }
        response["sourceAccountProofs"] = proofs;
    }
    match cached {
        local_simulation::Selection::ExactIn(c) => publish_simulation(&api, &id, &c, response),
        local_simulation::Selection::ExactOut(c) => {
            publish_exact_out_simulation(&api, &id, &c, response)
        }
    }
}
