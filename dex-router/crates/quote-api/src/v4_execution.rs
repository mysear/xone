use super::{err, json, now_ms, Api, Result, Value};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use xone_domain::{hash, singleton::ZERO_ADDRESS, Amount, Pool};
use xone_execution_plan::v4_single::{self, BoundV4Swap, Executor, INFINITY_BIN, INFINITY_CL};
use xone_routing::Funds;

const PROFILE: &str = "uniswap-v4-advanced";

pub(super) fn configuration<'a>(
    api: &'a xone_config::Api,
    pool: &Pool,
) -> Option<(Executor<'a>, &'a BTreeMap<String, String>)> {
    let (config, vault) = match pool.protocol.as_str() {
        PROFILE => (api.v4_execution.get(&pool.chain_key)?, None),
        INFINITY_BIN | INFINITY_CL => {
            let manager = pool.infinity_bin.as_ref().map(|s| &s.manager).or_else(|| {
                pool.singleton_advanced
                    .as_ref()
                    .map(|s| &s.snapshot.manager)
            })?;
            let config = api.infinity_execution.get(&pool.chain_key)?.get(manager)?;
            if pool.infinity_bin.as_ref().is_some_and(|s| {
                s.vault != config.vault || s.vault_code_sha256 != config.vault_code_sha256
            }) {
                return None;
            }
            (
                &config.transaction,
                Some((config.vault.as_str(), config.vault_code_sha256.as_str())),
            )
        }
        _ => return None,
    };
    [&pool.token0, &pool.token1]
        .into_iter()
        .all(|token| {
            if token == ZERO_ADDRESS {
                return true;
            }
            let Some(digest) = config.token_code_sha256.get(token) else {
                return false;
            };
            pool.infinity_bin.as_ref().is_none_or(|state| {
                digest
                    == if token == &pool.token0 {
                        &state.token0_code_sha256
                    } else {
                        &state.token1_code_sha256
                    }
            })
        })
        .then_some((
            Executor {
                address: &config.executor,
                code_sha256: &config.executor_code_sha256,
                infinity_vault: vault,
            },
            &config.token_code_sha256,
        ))
}

fn token_codes<'a>(
    pair: [&'a str; 2],
    configured: &'a BTreeMap<String, String>,
) -> Result<BTreeMap<&'a str, &'a str>> {
    pair.into_iter()
        .filter(|token| *token != ZERO_ADDRESS)
        .map(|token| {
            configured
                .get(token)
                .map(|digest| (token, digest.as_str()))
                .ok_or_else(|| err("EVM_RPC_TOKEN_CODE_REQUIRED"))
        })
        .collect()
}

pub(super) fn describe_executor(
    execution: &mut Value,
    pool: &Pool,
    executor: Executor<'_>,
    tokens: &BTreeMap<String, String>,
) -> Result<()> {
    let (manager, code, hooks, fee, parameters, spacing) = if let Some(bin) = &pool.infinity_bin {
        (
            &bin.manager,
            &bin.manager_code_sha256,
            &bin.hooks,
            bin.key_fee(),
            &bin.parameters,
            0,
        )
    } else {
        let state = pool
            .singleton_advanced
            .as_ref()
            .ok_or_else(|| err("V4_SINGLE_POOL_BINDING"))?;
        let cl = &state.snapshot;
        (
            &cl.manager,
            &cl.manager_code_sha256,
            &cl.hooks,
            state.key_fee,
            &cl.parameters,
            cl.core.tick_spacing,
        )
    };
    let infinity = executor.infinity_vault.map(|(vault, digest)| {
        json!({
            "vault":vault, "vault_code_sha256":digest, "is_bin":pool.protocol == INFINITY_BIN
        })
    });
    execution["singleton"] = json!({
        "executor":executor.address, "executorCodeSha256":executor.code_sha256,
        "manager":manager, "managerCodeSha256":code, "hooks":hooks,
        "keyFee":fee, "parameters":parameters, "tickSpacing":spacing,
        "infinity":infinity, "poolStateHash":hash(pool)?,
        "tokenCodeSha256":token_codes([&pool.token0, &pool.token1], tokens)?
    });
    Ok(())
}

fn replay_exact_in(quote: &super::Cached, executor: Executor<'_>) -> Result<BoundV4Swap> {
    let replay = xone_optimizer::evaluate_allocation_with_funds(
        &quote.view.pools,
        &quote.plan.allocation.routes,
        &Amount::zero(),
        Funds {
            sender: &quote.plan.context.caller,
            recipient: &quote.plan.context.recipient,
        },
    )?;
    if hash(&replay)? != hash(&quote.plan.allocation)?
        || quote.response["routes"] != json!(replay.routes)
        || quote.response["consumedIn"] != json!(replay.sell_amount)
        || quote.response["grossBuyAmount"] != json!(replay.gross_buy_amount)
        || quote.response.get("routeSettlements").is_some()
        || quote.response.get("routeSettlementHash").is_some()
    {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    v4_single::bind_exact_in(&quote.plan, &quote.view.pools, executor)
}

fn replay_exact_out(
    quote: &super::exact_out::ExactOutCached,
    executor: Executor<'_>,
) -> Result<BoundV4Swap> {
    let [route] = quote.plan.allocation.routes.as_slice() else {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    };
    let allocation = &quote.plan.allocation;
    let replay = xone_optimizer::exact_out::evaluate_allocation(
        &quote.view.pools,
        &[xone_optimizer::exact_out::ExactOutProposal {
            edges: route.edges.clone(),
            amount_out: route.output_target().clone(),
        }],
        &allocation.target_output,
        &allocation.input_budget,
        Funds {
            sender: &quote.plan.context.caller,
            recipient: &quote.plan.context.recipient,
        },
    )?;
    let settlements = super::exact_out::route_settlements(&replay)?;
    if hash(&replay)? != hash(allocation)?
        || quote.response["routes"] != json!(replay.routes)
        || quote.response["consumedIn"] != json!(replay.required_input)
        || quote.response["requiredSellAmount"] != json!(replay.required_input)
        || quote.response["grossBuyAmount"] != json!(replay.gross_output())
        || quote.response["buyAmount"] != json!(replay.target_output)
        || quote.response["routeSettlements"] != settlements
        || quote.response["routeSettlementHash"]
            != super::exact_out::settlement_hash(&quote.plan.plan_hash, &settlements)?
    {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    v4_single::bind_exact_out(&quote.plan, &quote.view.pools, executor)
}

pub(super) async fn build(api: &Api, id: &str, deadline: Instant) -> Result<Option<Value>> {
    let started = Instant::now();
    if api.config.config.api.v4_execution.is_empty()
        && api.config.config.api.infinity_execution.is_empty()
    {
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
    let (view, context, bound, token_digests, plan_hash, kind, expires, quote, evidence) =
        if let Some(quote) = &exact_in {
            let [route] = quote.plan.allocation.routes.as_slice() else {
                return Ok(None);
            };
            let [edge] = route.path.edges.as_slice() else {
                return Ok(None);
            };
            let Some((executor, token_digests)) = quote
                .view
                .pools
                .iter()
                .find(|pool| pool.pool_id == edge.pool_id)
                .and_then(|pool| configuration(&api.config.config.api, pool))
            else {
                return Ok(None);
            };
            let bound = api.replay_for_build(deadline, || replay_exact_in(quote, executor))?;
            (
                &quote.view,
                &quote.plan.context,
                bound,
                token_digests,
                &quote.plan.plan_hash,
                "EXACT_IN",
                quote.expires,
                &quote.response,
                quote.quote_verification_evidence.as_ref(),
            )
        } else if let Some(quote) = &exact_out {
            let [route] = quote.plan.allocation.routes.as_slice() else {
                return Ok(None);
            };
            let [edge] = route.edges.as_slice() else {
                return Ok(None);
            };
            let Some((executor, token_digests)) = quote
                .view
                .pools
                .iter()
                .find(|pool| pool.pool_id == edge.pool_id)
                .and_then(|pool| configuration(&api.config.config.api, pool))
            else {
                return Ok(None);
            };
            let bound = api.replay_for_build(deadline, || replay_exact_out(quote, executor))?;
            (
                &quote.view,
                &quote.plan.context,
                bound,
                token_digests,
                &quote.plan.plan_hash,
                "EXACT_OUT",
                quote.expires,
                &quote.response,
                quote.quote_verification_evidence.as_ref(),
            )
        } else {
            return Ok(None);
        };
    let check = || -> Result<()> {
        if expires <= now_ms() || context.deadline_ms / 1000 <= now_ms() / 1000 {
            return Err(err("QUOTE_EXPIRED"));
        }
        api.check_view(view)?;
        api.check_quote_prices(quote)?;
        if api.replica.view(&context.chain_key)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    };
    check()?;
    super::execution_binding::verify(id, view, context, plan_hash, quote)?;
    check_binding(quote, plan_hash, kind, &bound, evidence)?;
    api.check_cached_state_policy(view, quote, deadline).await?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == context.chain_key)
        .ok_or_else(|| err("V4_EXECUTION_CONFIG"))?;
    let [url] = chain.rpc_urls.as_slice() else {
        return Err(err("V4_EXECUTION_CONFIG"));
    };
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| err("RATE_LIMITED"))?;
    tokio::time::timeout_at(
        deadline.into(),
        xone_execution_preparation::evm_rpc::verify_singleton_executor(
            url,
            &chain.genesis_hash,
            &view.reference,
            context,
            &bound,
            token_digests,
        ),
    )
    .await
    .map_err(|_| err("EVM_RPC_TIMEOUT"))??;
    drop(_permit);
    if let Some(evidence) = evidence {
        let verify_deadline =
            deadline.min(started + Duration::from_millis(api.config.config.api.quote_timeout_ms));
        api.recheck_verified_quote(Some(evidence), view, expires, verify_deadline)
            .await?;
    }
    api.check_cached_state_policy(view, quote, deadline).await?;
    check()?;
    Ok(Some(template(
        quote,
        context,
        &bound,
        token_digests,
        evidence,
    )?))
}

fn check_binding(
    quote: &Value,
    plan_hash: &str,
    kind: &str,
    bound: &BoundV4Swap,
    evidence: Option<&Value>,
) -> Result<()> {
    let input = if kind == "EXACT_OUT" {
        "maxSellAmount"
    } else {
        "sellAmount"
    };
    if quote["kind"] != kind
        || quote["planHash"] != plan_hash
        || quote[input] != json!(bound.input_limit)
        || quote["minBuyAmount"] != json!(bound.output_limit)
        || quote["refund"] != "0"
    {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    let verification = &quote["verification"];
    if let Some(evidence) = evidence {
        let node = &evidence["nodeSimulation"];
        if verification["level"] != "VERIFIED"
            || verification["success"] != true
            || verification["evidenceId"] != hash(evidence)?
            || evidence["planHash"] != plan_hash
            || evidence["snapshotRef"] != quote["snapshotRef"]
            || evidence["requestHash"] != quote["requestHash"]
            || node["bindingHash"] != bound.binding_hash
            || node["settlement"]["actualInputConsumed"] != quote["consumedIn"]
            || node["settlement"]["actualBuyAmount"] != quote["grossBuyAmount"]
            || node["executionContextBlockHash"] != verification["executionContextBlockHash"]
        {
            return Err(err("SIMULATION_FAILED"));
        }
    } else if verification["level"] != "INDICATIVE" || verification["success"] != false {
        return Err(err("SIMULATION_FAILED"));
    }
    Ok(())
}

fn template(
    quote: &Value,
    context: &xone_execution_plan::Context,
    bound: &BoundV4Swap,
    token_digests: &BTreeMap<String, String>,
    evidence: Option<&Value>,
) -> Result<Value> {
    let approval = (context.sell_token != ZERO_ADDRESS).then(|| {
        super::evm_approval::Requirement {
            token: context.sell_token.clone(),
            owner: context.caller.clone(),
            spender: bound.transaction.to.clone(),
            input: bound.input_limit.clone(),
        }
        .disclose(None, &bound.binding_hash, "QUOTE_PLAN")
    });
    // The executor transfers only the difference between msg.value and the
    // actual debit to msg.sender. No refund has occurred at build time.
    let exact_out = quote["kind"] == "EXACT_OUT";
    let refund = (exact_out && context.sell_token == ZERO_ADDRESS).then(|| json!({
        "recipient":context.caller, "paidLimit":bound.input_limit, "basis":"MSG_VALUE_MINUS_ACTUAL_INPUT"
    }));
    let adapter = if bound.infinity.is_some() {
        "xone-infinity-single/1"
    } else {
        "xone-v4-single/1"
    };
    let mut result = json!({
        "quoteId":quote["quoteId"], "quoteViewId":quote["quoteViewId"], "quoteKind":quote["kind"],
        "planHash":quote["planHash"], "snapshotRef":quote["snapshotRef"],
        "binding":bound, "bindingHash":bound.binding_hash, "transaction":bound.transaction,
        "executionBindingHash":quote["executionBindingHash"], "executionAdapterVersion":adapter,
        "costsHash":quote["executionBinding"]["costsHash"], "executorFee":{"amount":"0","recipient":null},
        "tokenCodeSha256":token_codes([&context.sell_token, &context.buy_token],token_digests)?,
        "nativeRefund":refund,
        "callerApproval": approval, "independentExecutionVerified": evidence.is_some(), "productionReady": false,
    });
    if exact_out {
        result["routeSettlements"] = quote["routeSettlements"].clone();
        result["routeSettlementHash"] = quote["routeSettlementHash"].clone();
    }
    if evidence.is_some() {
        result["quoteVerificationEvidenceId"] = quote["verification"]["evidenceId"].clone();
    }
    result["buildHash"] = hash(&result)?.into();
    Ok(result)
}

#[cfg(test)]
mod tests;
