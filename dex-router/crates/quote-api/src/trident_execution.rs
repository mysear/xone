use super::{err, failure, json, now_ms, Api, HttpError, Result, SimulationRequest, Value};
use axum::Json;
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

pub(super) async fn build_checked(
    api: &Api,
    id: &str,
    deadline: Instant,
) -> std::result::Result<Json<Value>, HttpError> {
    let Json(evidence) = super::run_simulation(
        api,
        id,
        deadline,
        SimulationRequest {
            check_trident_source_state: true,
            check_trident_execution_context: true,
            check_evm_simulation: true,
            ..Default::default()
        },
    )
    .await?;
    let bad = || failure(err("SIMULATION_FAILED"));
    if evidence["verification"]["success"] != true
        || evidence["sourceAccountProofs"]["headerHashVerified"] != true
        || evidence["tridentExecutionContext"]["authority"] != "HASH_VERIFIED_BOR_HEADER"
        || evidence["nodeSimulation"]["authority"] != "HASH_PINNED_BOR_RPC_SIMULATION"
    {
        return Err(bad());
    }
    let mut result = build(api, id, deadline, Some(&evidence["tridentExecutionContext"]))
        .await
        .map_err(failure)?
        .ok_or_else(bad)?;
    for field in [
        "quoteId", "quoteKind", "quoteViewId", "planHash", "snapshotRef", "bindingHash", "transaction",
    ] {
        if result[field].is_null() || result[field] != evidence[field] {
            return Err(bad());
        }
    }
    let node = &evidence["nodeSimulation"];
    let observed = &result["nodeObservation"]["simulation"];
    if result["callerApproval"]["status"] != "SUFFICIENT"
        || observed["spent"].is_null()
        || observed["received"].is_null()
        || observed["spent"] != node["settlement"]["actualInputConsumed"]
        || observed["received"] != node["settlement"]["actualBuyAmount"]
        || node["bindingHash"] != result["bindingHash"]
        || node["sourceBlockHash"] != evidence["sourceAccountProofs"]["blockHash"]
        || node["executionContextBlockHash"] != evidence["tridentExecutionContext"]["blockHash"]
    {
        return Err(bad());
    }
    result.as_object_mut().ok_or_else(bad)?.remove("buildHash");
    for field in [
        "transactionContext", "bundleHash", "sourceAccountProofs", "tridentExecutionContext", "nodeSimulation",
    ] {
        result[field] = evidence[field].clone();
    }
    result["simulationEvidenceHash"] = hash(&evidence).map_err(failure)?.into();
    result["independentExecutionVerified"] = true.into();
    result["buildHash"] = hash(&result).map_err(failure)?.into();
    Ok(Json(result))
}

pub(super) async fn build(
    api: &Api,
    id: &str,
    deadline: Instant,
    verified_context: Option<&Value>,
) -> Result<Option<Value>> {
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
    let (view, context, response, expires, plan_hash, bound, settlement) = if let Some(quote) = &exact_in {
        let [route] = quote.plan.allocation.routes.as_slice() else {
            return Ok(None);
        };
        let Some(executor) = route_executor(api, &quote.view.pools, &route.path.edges) else {
            return Ok(None);
        };
        let context = &quote.plan.context;
        let (bound, settlement) = api.replay_for_build(deadline, || {
            let settlements = super::replay_exact_in_settlements(
                &quote.view.pools,
                &quote.plan.allocation,
                Some(xone_routing::Funds {
                    sender: &context.caller,
                    recipient: &context.recipient,
                }),
                || Instant::now() < deadline,
            )?.ok_or_else(|| err("BUDGET_EXHAUSTED"))?;
            let digest = super::exact_in_settlement_hash(&quote.plan.plan_hash, &settlements)?;
            if quote.response.get("routeSettlements").is_some_and(|stored| stored != &settlements)
                || quote.response.get("routeSettlementHash").is_some_and(|stored| stored != &digest)
            {
                return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
            }
            let bound = trident::bind_exact_in(&quote.plan, &quote.view.pools, executor)?;
            Ok((bound, (settlements, digest)))
        })?;
        (
            &quote.view,
            &quote.plan.context,
            &quote.response,
            quote.expires,
            &quote.plan.plan_hash,
            bound,
            Some(settlement),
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
        let (bound, settlement) = api.replay_for_build(deadline, || {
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
            let settlements = super::exact_out::route_settlements(&replay)?;
            let digest = super::exact_out::settlement_hash(&quote.plan.plan_hash, &settlements)?;
            if quote.response.get("routeSettlements").is_some_and(|stored| stored != &settlements)
                || quote.response.get("routeSettlementHash").is_some_and(|stored| stored != &digest)
            {
                return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
            }
            let bound = trident::bind_exact_out(&quote.plan, &quote.view.pools, executor)?;
            Ok((bound, (settlements, digest)))
        })?;
        (
            &quote.view,
            context,
            &quote.response,
            quote.expires,
            &quote.plan.plan_hash,
            bound,
            Some(settlement),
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
    super::execution_binding::verify(id, view, context, plan_hash, response)?;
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
        let observed = xone_execution_preparation::evm_rpc::verify_trident_executor(
            url,
            &chain.genesis_hash,
            &view.reference,
            &bound,
            deadline,
        )
        .await?;
        if let Some(expected) = verified_context {
            let backend = api.evm_simulation_for(&view.reference.block.chain_key)
                .ok_or_else(|| err("INDEPENDENT_SIMULATION_UNAVAILABLE"))?;
            let current = tokio::time::timeout_at(
                deadline.into(),
                super::evm_receipt::verify_trident_execution_context(api, backend.fixture()),
            )
            .await
            .map_err(|_| err("SIMULATION_TIMEOUT"))??;
            if &current != expected {
                return Err(err("TRIDENT_EXECUTION_CONTEXT_MISMATCH"));
            }
        }
        observed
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
    if let Some((settlements, digest)) = settlement {
        result["routeSettlements"] = settlements;
        result["routeSettlementHash"] = digest.into();
    }
    result["buildHash"] = hash(&result)?.into();
    Ok(Some(result))
}
