use super::{err, json, now_ms, Api, Result, Value};
use std::time::Instant;
use xone_domain::{hash, Pool};
use xone_execution_plan::curve_ng;

pub(super) fn describe_executor(execution: &mut Value, pool: &Pool, executor: &str) -> Result<()> {
    let state = pool
        .multi_asset
        .as_ref()
        .ok_or_else(|| err("CURVE_NG_EXECUTION_POOL"))?;
    // Asset indices in calldata refer to the complete on-chain coin array.
    execution["curveNg"] = json!({
        "executor": executor,
        "poolCodeSha256": state.code_sha256,
        "assets": state.assets.iter().map(|asset| &asset.token).collect::<Vec<_>>(),
    });
    Ok(())
}

pub(super) fn executor<'a>(api: &'a Api, pool: &Pool) -> Option<&'a str> {
    if !curve_ng::supports(pool) {
        return None;
    }
    Some(
        api.config
            .config
            .api
            .curve_ng_execution
            .get(&pool.chain_key)?
            .get(&pool.pool_id)?,
    )
}

pub(super) async fn build(api: &Api, id: &str, deadline: Instant) -> Result<Option<Value>> {
    if api.config.config.api.curve_ng_execution.is_empty() {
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
    let [edge] = route.path.edges.as_slice() else {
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
    let Some(target) = executor(api, pool) else {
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
    super::execution_binding::verify(id, view, context, &quote.plan.plan_hash, &quote.response)?;
    api.check_cached_state_policy(view, &quote.response, deadline)
        .await?;
    let bound = api.replay_for_build(deadline, || {
        curve_ng::bind(&quote.plan, &view.pools, target)
    })?;
    check_allocation(&quote.response, &quote.plan, &bound)?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == context.chain_key)
        .ok_or_else(|| err("CURVE_NG_EXECUTION_CONFIG"))?;
    let [url] = chain.rpc_urls.as_slice() else {
        return Err(err("CURVE_NG_EXECUTION_CONFIG"));
    };
    {
        let _permit = api
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| err("RATE_LIMITED"))?;
        xone_execution_preparation::evm_rpc::verify_curve_ng_executor(
            url,
            &chain.genesis_hash,
            &view.reference,
            context,
            &bound,
            pool,
            deadline,
        )
        .await?;
    }
    api.check_cached_state_policy(view, &quote.response, deadline)
        .await?;
    check()?;
    template(&quote.response, context, &bound).map(Some)
}

fn check_allocation(
    quote: &Value,
    plan: &xone_execution_plan::Plan,
    bound: &curve_ng::BoundSwap,
) -> Result<()> {
    // bind() independently replays the single route using the caller's funds.
    // Ensure the selected public quote is that same allocation and limit.
    if quote["kind"] != "EXACT_IN"
        || quote["planHash"] != bound.plan_hash
        || quote["routes"] != json!(plan.allocation.routes)
        || quote["sellAmount"] != json!(bound.input)
        || quote["consumedIn"] != json!(bound.input)
        || quote["minBuyAmount"] != json!(bound.minimum_received)
        || quote["grossBuyAmount"] != json!(plan.allocation.gross_buy_amount)
        || quote["refund"] != "0"
        || quote.get("executionSelectionHash").is_some()
        || quote.get("routeSettlements").is_some()
        || quote.get("routeSettlementHash").is_some()
    {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    Ok(())
}

fn template(
    quote: &Value,
    context: &xone_execution_plan::Context,
    bound: &curve_ng::BoundSwap,
) -> Result<Value> {
    let binding_hash = bound.binding_hash()?;
    let approval = super::evm_approval::Requirement {
        token: context.sell_token.clone(),
        owner: context.caller.clone(),
        spender: bound.transaction.to.clone(),
        input: bound.input.clone(),
    }
    .disclose(None, &binding_hash, "QUOTE_PLAN");
    let mut result = json!({
        "quoteId": quote["quoteId"], "quoteViewId": quote["quoteViewId"], "quoteKind": "EXACT_IN",
        "planHash": bound.plan_hash, "snapshotRef": quote["snapshotRef"], "bindingHash": binding_hash,
        "executionBindingHash": quote["executionBindingHash"], "executionAdapterVersion":"xone-curve-ng-swap/1",
        "costsHash": quote["executionBinding"]["costsHash"], "executorFee":{"amount":"0","recipient":null},
        "binding": bound, "transaction": bound.transaction, "callerApproval": approval,
        "independentExecutionVerified": false, "productionReady": false,
    });
    result["buildHash"] = hash(&result)?.into();
    Ok(result)
}

#[cfg(test)]
mod tests;
