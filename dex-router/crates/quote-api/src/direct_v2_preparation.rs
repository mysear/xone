//! Read-only, fixed-amount DirectV2Swap preflight. It does not install a
//! Router02/PancakeV3 worker preparation or grant permission to submit.
use super::*;
use local_simulation::Selection;
use xone_execution_plan::{
    direct_v2::{bind, Executor},
    ordered_v2::SplitPlan,
};
use xone_execution_preparation::evm_rpc::{direct_v2, Request};
use xone_routing::exact_out::{funded_combination_pool, single_pair_profile};

#[cfg(test)]
mod tests;

pub(super) const ENDPOINT: &str = "/v1/quotes/{id}/prepare-direct-v2";

pub(super) fn available(api: &Api, pool: &Pool) -> bool {
    let Some(cfg) = api
        .config
        .config
        .api
        .direct_v2_preparation
        .get(&pool.chain_key)
    else {
        return false;
    };
    if !single_pair_profile(&pool.chain_key, &pool.protocol)
        || !funded_combination_pool(pool)
        || !cfg.token_code_sha256.contains_key(&pool.token0)
        || !cfg.token_code_sha256.contains_key(&pool.token1)
    {
        return false;
    }
    let reserves = [&pool.reserve0, &pool.reserve1];
    let pin = cfg.pool_code_sha256.get(&pool.pool_id);
    if pool.protocol == "pancake-v2" {
        pool.v2.as_ref().is_some_and(|pair| {
            pin == Some(&pair.code_sha256)
                && cfg.factory_code_sha256 == xone_domain::v2_swap::PANCAKE_FACTORY_CODE_SHA256
                && pair
                    .swap
                    .as_ref()
                    .is_some_and(|s| s.unlocked && [&s.raw_balance0, &s.raw_balance1] == reserves)
        })
    } else {
        pool.stable.as_ref().is_some_and(|pair| {
            pin == Some(&pair.code_sha256)
                && cfg.factory_code_sha256 == pair.factory_code_sha256
                && cfg.executor != pair.factory
                && cfg.executor != pair.implementation
                && pair.raw_balances() == Some(reserves)
        })
    }
}

fn executor(key: &str, cfg: &xone_config::DirectV2PreparationConfig) -> Executor {
    Executor {
        chain_key: key.to_owned(),
        target: cfg.executor.clone(),
        code_sha256: cfg.executor_code_sha256.clone(),
    }
}

// Publish only the pins needed to check this pool's preflight in either direction.
pub(super) fn describe_router(api: &Api, pool: &Pool) -> Result<Value> {
    let missing = || err("EVM_PREPARATION_NOT_CONFIGURED");
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == pool.chain_key)
        .ok_or_else(missing)?;
    let (factory, implementation, implementation_hash) = if pool.protocol == "pancake-v2" {
        (&pool.v2.as_ref().ok_or_else(missing)?.factory, None, None)
    } else {
        let state = pool.stable.as_ref().ok_or_else(missing)?;
        (
            &state.factory,
            Some(&state.implementation),
            Some(&state.implementation_code_sha256),
        )
    };
    let cfg = api
        .config
        .config
        .api
        .direct_v2_preparation
        .get(&pool.chain_key)
        .ok_or_else(missing)?;
    let mut layouts = json!({});
    for token in [&pool.token0, &pool.token1] {
        if let Some(layout) = cfg.token_storage_layouts.get(token) {
            layouts[token.as_str()] = json!({
                "codeSha256": layout.code_sha256,
                "balanceSlot": layout.balance_slot,
                "allowanceSlot": layout.allowance_slot
            });
        }
    }
    let mode = |token: &str| {
        if cfg.max_allowance_code_sha256.contains_key(token) {
            direct_v2::AllowanceMode::PreserveMax
        } else {
            direct_v2::AllowanceMode::Decrement
        }
    };
    Ok(json!({
        "executor": executor(&pool.chain_key, cfg),
        "genesisHash": chain.genesis_hash,
        "factory": factory,
        "implementation": implementation,
        "implementationCodeSha256": implementation_hash,
        "poolStateHash": hash(pool)?,
        "poolCodeSha256": cfg.pool_code_sha256.get(&pool.pool_id).ok_or_else(missing)?,
        "factoryCodeSha256": cfg.factory_code_sha256,
        "opOracleCodeSha256": cfg.op_oracle_code_sha256,
        "tokenCodeSha256": {
            (pool.token0.as_str()): cfg.token_code_sha256.get(&pool.token0).ok_or_else(missing)?,
            (pool.token1.as_str()): cfg.token_code_sha256.get(&pool.token1).ok_or_else(missing)?,
        },
        "tokenStorageLayouts": layouts,
        "allowanceModes": {
            (pool.token0.as_str()): mode(&pool.token0),
            (pool.token1.as_str()): mode(&pool.token1),
        }
    }))
}

fn config(api: &Api, key: &str) -> Result<direct_v2::Config> {
    let settings = &api.config.config;
    let missing = || err("EVM_PREPARATION_NOT_CONFIGURED");
    let chain = settings
        .chains
        .iter()
        .find(|c| c.key == key)
        .ok_or_else(missing)?;
    let [url] = chain.rpc_urls.as_slice() else {
        return Err(missing());
    };
    let cfg = settings
        .api
        .direct_v2_preparation
        .get(key)
        .ok_or_else(missing)?;
    cfg.validate(key)?;
    Ok(direct_v2::Config {
        url: url.clone(),
        genesis_hash: chain.genesis_hash.clone(),
        executor: executor(key, cfg),
        token_code_sha256: cfg.token_code_sha256.clone(),
        max_allowance_code_sha256: cfg.max_allowance_code_sha256.clone(),
        pool_code_sha256: cfg.pool_code_sha256.clone(),
        factory_code_sha256: cfg.factory_code_sha256.clone(),
        op_oracle_code_sha256: cfg.op_oracle_code_sha256.clone(),
    })
}

fn current(api: &Api, id: &str, quote: &Selection) -> Result<()> {
    preparation::check_ordered_quote(api, id, quote)?;
    api.check_view(quote.view())?;
    if api.replica.view(&quote.context().chain_key)?.view_id != quote.view().view_id {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    Ok(())
}

pub(super) async fn prepare(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> std::result::Result<Json<Value>, HttpError> {
    let started = Instant::now();
    api.admit_admin(&headers, Bucket::Quote)?;
    let request: Request = serde_json::from_slice(&body)
        .map_err(|_| failure(err("EVM_PREPARATION_REQUEST_INVALID")))?;
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    let selected = preparation::select(&api, &id).map_err(failure)?;
    current(&api, &id, &selected).map_err(failure)?;
    let remaining = selected.expires().saturating_sub(now_ms());
    let deadline = (started + Duration::from_secs(15))
        .min(Instant::now() + Duration::from_millis(remaining.min(15_000)));
    let result = tokio::time::timeout_at(
        deadline.into(),
        preflight(&api, &id, &selected, request, deadline),
    )
    .await
    .map_err(|_| {
        failure(err(if now_ms() >= selected.expires() {
            "QUOTE_EXPIRED"
        } else {
            "EVM_RPC_TIMEOUT"
        }))
    })?
    .map_err(failure)?;
    // A quote may have been evicted or replaced during the RPC sequence.
    let latest = preparation::select(&api, &id).map_err(failure)?;
    current(&api, &id, &latest).map_err(failure)?;
    if latest.plan_hash() != selected.plan_hash()
        || latest.view().view_id != selected.view().view_id
        || latest.response()["executionBindingHash"] != selected.response()["executionBindingHash"]
    {
        return Err(failure(err("QUOTE_STATE_CHANGED")));
    }
    if Instant::now() >= deadline {
        return Err(failure(err("EVM_RPC_TIMEOUT")));
    }
    Ok(Json(result))
}

async fn preflight(
    api: &Api,
    id: &str,
    selected: &Selection,
    request: Request,
    deadline: Instant,
) -> Result<Value> {
    let q = selected.response();
    let view = selected.view();
    let ctx = selected.context();
    let cfg = config(api, &ctx.chain_key)?;
    let (plan, budget, limit, unused) = match selected {
        Selection::ExactIn(c) => (
            SplitPlan::ExactIn(c.plan.clone()),
            &q["sellAmount"],
            &q["sellAmount"],
            json!("0"),
        ),
        Selection::ExactOut(c) => (
            SplitPlan::ExactOut(c.plan.clone()),
            &q["inputBudget"],
            &q["maxSellAmount"],
            q["unusedInputBudget"].clone(),
        ),
    };
    api.check_cached_state_policy(view, q, deadline).await?;
    let bound = bind(&plan, &view.pools, &cfg.executor, now_ms())?;
    let capture = direct_v2::prepare(&cfg, &plan, &view.pools, request).await?;
    api.check_cached_state_policy(view, q, deadline).await?;
    let component = &capture.result;
    let funding = &capture.funding;
    if component["plan_hash"] != q["planHash"]
        || component["snapshot_hash"] != hash(&view.reference)?
        || component["binding_hash"] != bound.binding_hash
        || component["required_input"] != q["consumedIn"]
        || q["consumedIn"] != bound.amount_in.to_string()
        || q["grossBuyAmount"] != bound.amount_out.to_string()
        || q["refund"] != "0"
        || component["funding_observation_hash"] != hash(funding)?
        || funding.caller != ctx.caller
        || funding.sell_token != ctx.sell_token
        || funding.spender != cfg.executor.target
        || (component["ready"] == true
            && component["transaction"]["data"] != bound.transaction.data)
    {
        return Err(err("PREPARATION_EVM_OBSERVATION_BINDING"));
    }
    // DirectV2 transfers the fixed spend, never the full ExactOut budget.
    let approval = evm_approval::Requirement {
        token: ctx.sell_token.clone(),
        owner: ctx.caller.clone(),
        spender: funding.spender.clone(),
        input: bound.amount_in,
    }
    .disclose(
        Some(&funding.allowance),
        &bound.binding_hash,
        "CONFIGURED_RPC_OBSERVATION",
    );
    let mut response = json!({
        "schemaVersion":1,"quoteId":id,"quoteKind":q["kind"],"quoteViewId":view.view_id,
        "snapshotRef":view.reference,"planHash":bound.plan_hash,"executionBindingHash":q["executionBindingHash"],
        "costsHash":q["executionBinding"]["costsHash"],"executionAdapterVersion":"direct-v2/1",
        "bindingHash":bound.binding_hash,"poolId":bound.pool_id,"poolStateHash":bound.pool_state_hash,
        "caller":ctx.caller,"recipient":ctx.recipient,"executor":bound.executor,"deadlineMs":ctx.deadline_ms,
        "requiredInput":q["consumedIn"],"inputLimit":limit,"inputBudget":budget,"unusedInputBudget":unused,
        "grossBuyAmount":bound.amount_out,"callerApproval":approval,"allowancePolicy":component["allowance_policy"],
        "ready":component["ready"],"blockers":component["blockers"],"requiredSigners":component["required_signers"],
        "transaction":component["rpc_transaction"],"unsignedTransaction":component["unsigned_transaction"],
        "fundingObservation":funding,"feeContext":capture.fees,"maxNetworkFee":component["max_network_fee"],
        "opFees":component["op_fees"],"component":component,"signed":false,"submitted":false,
        "independentExecutionVerified":false,"chainFeesComplete":false,"productionReady":false
    });
    response["preparationHash"] = hash(&response)?.into();
    Ok(response)
}
