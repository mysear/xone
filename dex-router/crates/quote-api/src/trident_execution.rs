use super::{err, json, now_ms, Api, Result, Value};
use std::time::Instant;
use xone_domain::{hash, Pool};
use xone_execution_plan::trident;

pub(super) fn executor<'a>(
    config: &'a xone_config::Api,
    pool: &Pool,
) -> Option<&'a trident::Executor> {
    let state = pool.trident_constant_product.as_ref()?;
    config
        .trident_execution
        .get(&pool.chain_key)?
        .get(&state.factory.address)
        .filter(|executor| executor.matches_pool(pool))
}

pub(super) fn quote_pool_enabled(
    config: &xone_config::Api,
    pool: &Pool,
    request: &super::QuoteRequest,
) -> bool {
    if pool.protocol != xone_domain::trident::PROFILE {
        return true;
    }
    request.verification == "FAST"
        && executor(config, pool).is_some_and(|executor| {
            executor.contract.address != request.caller
                && executor.contract.address != request.recipient
                && executor.contract.address != pool.pool_id
        })
}

pub(super) async fn build(api: &Api, id: &str, deadline: Instant) -> Result<Option<Value>> {
    if api.config.config.api.trident_execution.is_empty() {
        return Ok(None);
    }
    let Some(quote) = api
        .cache
        .lock()
        .map_err(|_| err("CACHE_LOCK"))?
        .get(id)
        .cloned()
    else {
        return Ok(None);
    };
    let [route] = quote.plan.allocation.routes.as_slice() else {
        return Ok(None);
    };
    let Some(edge) = route.path.edges.first() else {
        return Ok(None);
    };
    let Some(pool) = quote
        .view
        .pools
        .iter()
        .find(|pool| pool.pool_id == edge.pool_id)
    else {
        return Ok(None);
    };
    let Some(executor) = executor(&api.config.config.api, pool) else {
        return Ok(None);
    };
    let context = &quote.plan.context;
    let view = &quote.view;
    let check = || -> Result<()> {
        let now = now_ms();
        if quote.expires <= now || context.deadline_ms / 1000 <= now / 1000 {
            return Err(err("QUOTE_EXPIRED"));
        }
        api.check_view(view)?;
        api.check_quote_prices(&quote.response)?;
        if api.replica.view(&context.chain_key)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    };
    check()?;
    api.check_cached_state_policy(view, &quote.response, deadline)
        .await?;
    let bound = api.replay_for_build(deadline, || {
        let allocation = xone_optimizer::evaluate_allocation(
            &view.pools,
            std::slice::from_ref(route),
            &xone_domain::Amount::zero(),
        )?;
        if allocation.gross_buy_amount != quote.plan.allocation.gross_buy_amount {
            return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
        }
        trident::bind_exact_in(&quote.plan, &view.pools, executor)
    })?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == context.chain_key)
        .ok_or_else(|| err("TRIDENT_EXECUTION_CONFIG"))?;
    let [url] = chain.rpc_urls.as_slice() else {
        return Err(err("TRIDENT_EXECUTION_CONFIG"));
    };
    {
        let _permit = api
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| err("RATE_LIMITED"))?;
        xone_execution_preparation::evm_rpc::verify_trident_executor(
            url,
            &chain.genesis_hash,
            &view.reference,
            &bound,
            deadline,
        )
        .await?;
    }
    api.check_cached_state_policy(view, &quote.response, deadline)
        .await?;
    check()?;
    let binding_hash = &bound.binding_hash;
    let approval = super::evm_approval::Requirement {
        token: context.sell_token.clone(),
        owner: context.caller.clone(),
        spender: executor.contract.address.clone(),
        input: bound.input.clone(),
    }
    .disclose(None, binding_hash, "QUOTE_PLAN");
    let mut result = json!({
        "quoteId": id, "quoteViewId": view.view_id, "quoteKind": "EXACT_IN",
        "planHash": quote.plan.plan_hash, "snapshotRef": view.reference, "bindingHash": binding_hash,
        "binding": bound, "transaction": bound.transaction, "callerApproval": approval,
        "independentExecutionVerified": false, "productionReady": false,
    });
    result["buildHash"] = hash(&result)?.into();
    Ok(Some(result))
}
