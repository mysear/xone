use super::{err, json, now_ms, Api, Result, Value};
use std::time::Instant;
use xone_domain::{hash, Pool};
use xone_execution_plan::trident;

pub(super) fn exact_in_settlements(
    pools: &[Pool],
    allocation: &xone_optimizer::Allocation,
    funds: Option<xone_routing::Funds<'_>>,
    can_continue: impl Fn() -> bool,
) -> Result<Option<Value>> {
    let uses_trident = |route: &xone_optimizer::AllocatedRoute| {
        route
            .path
            .edges
            .iter()
            .any(|edge| edge.protocol == xone_domain::trident::PROFILE)
    };
    if !allocation.routes.iter().any(uses_trident) || !can_continue() {
        return Ok(None);
    }
    let mut state = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let mut settlements = Vec::new();
    for (index, route) in allocation.routes.iter().enumerate() {
        if !can_continue() {
            return Ok(None);
        }
        if uses_trident(route) {
            let (trace, next) = xone_routing::evaluate_path_owned_with_trace(
                state,
                &route.path.edges,
                &route.amount_in,
                funds,
            )?;
            if trace.amounts.last() != Some(&route.amount_out) {
                return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
            }
            settlements.push(json!({"routeIndex": index, "tokens": route.path.tokens, "amounts": trace.amounts, "amountUnits": trace.amount_units}));
            state = next;
        } else {
            let (_, next) = xone_routing::evaluate_path_owned(
                state,
                &route.path.edges,
                &route.amount_in,
                funds,
            )?;
            state = next;
        }
    }
    Ok(Some(json!(settlements)))
}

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
    quote_mode_enabled(
        config,
        pool,
        &request.verification,
        &request.caller,
        &request.recipient,
        false,
    )
}

pub(super) fn quote_mode_enabled(
    config: &xone_config::Api,
    pool: &Pool,
    verification: &str,
    caller: &str,
    recipient: &str,
    exact_out: bool,
) -> bool {
    if pool.protocol != xone_domain::trident::PROFILE {
        return true;
    }
    verification == "FAST"
        && executor(config, pool).is_some_and(|executor| {
            (!exact_out || executor.exact_out)
                && executor.contract.address != caller
                && executor.contract.address != recipient
                && executor.contract.address != pool.pool_id
        })
}

fn route_executor<'a>(
    api: &'a Api,
    pools: &[Pool],
    edges: &[xone_routing::Edge],
) -> Option<&'a trident::Executor> {
    let first = edges.first()?;
    let pool = pools.iter().find(|pool| pool.pool_id == first.pool_id)?;
    executor(&api.config.config.api, pool)
}

pub(super) async fn build(api: &Api, id: &str, deadline: Instant) -> Result<Option<Value>> {
    if api.config.config.api.trident_execution.is_empty() {
        return Ok(None);
    }
    let exact_in = api
        .cache
        .lock()
        .map_err(|_| err("CACHE_LOCK"))?
        .get(id)
        .cloned();
    let exact_out = api
        .exact_out_cache
        .lock()
        .map_err(|_| err("CACHE_LOCK"))?
        .get(id)
        .cloned();
    let (view, context, response, expires, plan_hash, bound) = if let Some(quote) = &exact_in {
        let [route] = quote.plan.allocation.routes.as_slice() else {
            return Ok(None);
        };
        let Some(executor) = route_executor(api, &quote.view.pools, &route.path.edges) else {
            return Ok(None);
        };
        let bound = api.replay_for_build(deadline, || {
            let allocation = xone_optimizer::evaluate_allocation(
                &quote.view.pools,
                std::slice::from_ref(route),
                &xone_domain::Amount::zero(),
            )?;
            if allocation.gross_buy_amount != quote.plan.allocation.gross_buy_amount {
                return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
            }
            trident::bind_exact_in(&quote.plan, &quote.view.pools, executor)
        })?;
        (
            &quote.view,
            &quote.plan.context,
            &quote.response,
            quote.expires,
            &quote.plan.plan_hash,
            bound,
        )
    } else if let Some(quote) = &exact_out {
        let allocation = &quote.plan.allocation;
        let [route] = allocation.routes.as_slice() else {
            return Ok(None);
        };
        let Some(executor) = route_executor(api, &quote.view.pools, &route.edges)
            .filter(|executor| executor.exact_out)
        else {
            return Ok(None);
        };
        let context = &quote.plan.context;
        let bound = api.replay_for_build(deadline, || {
            let replay = xone_optimizer::exact_out::evaluate_allocation(
                &quote.view.pools,
                &[xone_optimizer::exact_out::ExactOutProposal {
                    edges: route.edges.clone(),
                    amount_out: route.output_target().clone(),
                }],
                &allocation.target_output,
                &allocation.input_budget,
                xone_routing::Funds {
                    sender: &context.caller,
                    recipient: &context.recipient,
                },
            )?;
            if hash(&replay)? != hash(allocation)? {
                return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
            }
            trident::bind_exact_out(&quote.plan, &quote.view.pools, executor)
        })?;
        (
            &quote.view,
            context,
            &quote.response,
            quote.expires,
            &quote.plan.plan_hash,
            bound,
        )
    } else {
        return Ok(None);
    };
    let check = || -> Result<()> {
        let now = now_ms();
        if expires <= now || context.deadline_ms / 1000 <= now / 1000 {
            return Err(err("QUOTE_EXPIRED"));
        }
        api.check_view(view)?;
        api.check_quote_prices(response)?;
        if api.replica.view(&context.chain_key)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    };
    check()?;
    api.check_cached_state_policy(view, response, deadline)
        .await?;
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
    let observation = {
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
        .await?
    };
    api.check_cached_state_policy(view, response, deadline)
        .await?;
    check()?;
    let binding_hash = &bound.binding_hash;
    let approval = super::evm_approval::Requirement {
        token: context.sell_token.clone(),
        owner: context.caller.clone(),
        spender: bound.executor.contract.address.clone(),
        input: bound.input.clone(),
    }
    .disclose(
        Some(&observation.allowance),
        binding_hash,
        "BLOCK_HASH_PINNED_RPC",
    );
    let mut result = json!({
        "quoteId": id, "quoteViewId": view.view_id, "quoteKind": if bound.exact_out { "EXACT_OUT" } else { "EXACT_IN" },
        "planHash": plan_hash, "snapshotRef": view.reference, "bindingHash": binding_hash,
        "binding": bound, "transaction": bound.transaction, "callerApproval": approval,
        "nodeObservation": observation,
        "independentExecutionVerified": false, "productionReady": false,
    });
    result["buildHash"] = hash(&result)?.into();
    Ok(Some(result))
}
