//! Fixed-input LFJ calls with optional snapshot or latest-block observations.
use super::{
    evm_approval, evm_request::SignedRequest, exact_out, failure, load_simulation_quote,
    local_simulation::Selection, now_ms, Api, HttpError,
};
use serde_json::{json, Value};
use std::time::Instant;
use xone_domain::{err, hash, Result};
use xone_execution_plan::{
    lfj_single::{self, BoundSwap, Executor},
    lfj_v3,
};
use xone_execution_preparation::evm_rpc::{self, LfjFees, LfjObservation};

const CHAIN: &str = "evm:43114";

#[derive(Clone, Copy)]
pub(super) enum Mode<'a> {
    Template,
    Funding,
    Simulation,
    Latest(&'a LfjFees),
    Signed(&'a SignedRequest),
}

impl<'a> Mode<'a> {
    fn fees(self) -> Option<&'a LfjFees> {
        match self {
            Self::Latest(fees) => Some(fees),
            Self::Signed(request) => Some(&request.fees),
            _ => None,
        }
    }
}

pub(super) async fn build(
    api: &Api,
    id: &str,
    deadline: Instant,
    mode: Mode<'_>,
) -> std::result::Result<Option<Value>, HttpError> {
    let config = &api.config.config;
    let single = config.api.lfj_single_execution.get(CHAIN);
    let mixed = config.api.lfj_v3_execution.get(CHAIN);
    if single.is_none() && mixed.is_none() {
        return Ok(None);
    }
    let cached = load_simulation_quote(api, id)?;
    let ctx = cached.context();
    let view = cached.view();
    let q = cached.response();
    if ctx.chain_key != CHAIN
        || q.get("executionSelectionHash").is_some()
        || q["verification"]["level"] != "INDICATIVE"
        || q["verification"]["success"] != false
    {
        return Ok(None);
    }
    let edges = match &cached {
        Selection::ExactIn(c) => {
            let [route] = c.plan.allocation.routes.as_slice() else {
                return Ok(None);
            };
            &route.path.edges
        }
        Selection::ExactOut(c) => {
            let [route] = c.plan.allocation.routes.as_slice() else {
                return Ok(None);
            };
            &route.edges
        }
    };
    let combined = lfj_v3::matches_route(edges);
    let executor = match (combined, mixed, single) {
        (true, Some(executor), _) if matches!(mode, Mode::Template) => executor,
        (false, _, Some(executor)) if lfj_single::matches_route(edges) => executor,
        _ => return Ok(None),
    };
    executor.validate().map_err(failure)?;
    if !config
        .simulation
        .evm_allowed_targets(CHAIN)
        .contains(&executor.target)
    {
        return Err(failure(err("EXECUTION_ADAPTER_UNSUPPORTED")));
    }
    let check = || -> Result<()> {
        let now = now_ms();
        if now >= cached.expires() || now >= ctx.deadline_ms {
            return Err(err("QUOTE_EXPIRED"));
        }
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        api.check_view(view)?;
        api.check_quote_prices(q)?;
        if api.replica.view(CHAIN)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    };
    check().map_err(failure)?;
    let executor = Executor {
        target: executor.target.clone(),
        code_sha256: executor.code_sha256.clone(),
    };
    let response = if combined {
        api.replay_for_build(deadline, || mixed_template(&cached, &executor))
            .map_err(failure)?
    } else {
        single_build(api, &cached, &executor, deadline, mode, &check).await?
    };
    api.check_cached_state_policy(view, q, deadline)
        .await
        .map_err(failure)?;
    let current = load_simulation_quote(api, id)?;
    if current.plan_hash() != cached.plan_hash() || current.view().view_id != view.view_id {
        return Err(failure(err("SNAPSHOT_REORGED")));
    }
    check().map_err(failure)?;
    Ok(Some(response))
}

async fn single_build(
    api: &Api,
    cached: &Selection,
    executor: &Executor,
    deadline: Instant,
    mode: Mode<'_>,
    check: impl Fn() -> Result<()>,
) -> std::result::Result<Value, HttpError> {
    let config = &api.config.config;
    let view = cached.view();
    let q = cached.response();
    let bound = api
        .replay_for_build(deadline, || bind(cached, executor))
        .map_err(failure)?;
    let observation = if matches!(mode, Mode::Template) {
        None
    } else {
        let chain = config
            .chains
            .iter()
            .find(|c| c.key == CHAIN)
            .ok_or_else(|| failure(err("PREPARATION_RPC_NOT_CONFIGURED")))?;
        let [url] = chain.rpc_urls.as_slice() else {
            return Err(failure(err("PREPARATION_RPC_NOT_CONFIGURED")));
        };
        let pool = view
            .pools
            .iter()
            .find(|p| bound.pool_state_hashes.contains_key(&p.pool_id))
            .ok_or_else(|| failure(err("MISSING_POOL")))?;
        let _permit = api
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure(err("RATE_LIMITED")))?;
        let signed_payload = if let Mode::Signed(request) = mode {
            if request.binding_hash != bound.binding_hash {
                return Err(failure(err("LFJ_SINGLE_SIGNED_MISMATCH")));
            }
            Some(
                xone_simulation::op_transaction::authenticate_lfj_single(
                    &bound.transaction,
                    &request.fees,
                    &request.transaction_hash,
                    &request.signed_transaction,
                )
                .map_err(failure)?,
            )
        } else {
            None
        };
        api.check_cached_state_policy(view, q, deadline)
            .await
            .map_err(failure)?;
        check().map_err(failure)?;
        let observed = if let Some(fees) = mode.fees() {
            evm_rpc::preflight_lfj_single(
                url,
                &chain.genesis_hash,
                &view.reference,
                pool,
                &bound,
                fees,
                deadline,
            )
            .await
        } else {
            evm_rpc::observe_lfj_single(
                url,
                &chain.genesis_hash,
                &view.reference,
                pool,
                &bound,
                matches!(mode, Mode::Simulation),
                deadline,
            )
            .await
        }
        .map_err(failure)?;
        check().map_err(failure)?;
        if let Some(unsigned) = signed_payload {
            if observed
                .preflight
                .as_ref()
                .is_none_or(|f| f.unsigned_transaction != unsigned)
            {
                return Err(failure(err("LFJ_SINGLE_SIGNED_MISMATCH")));
            }
        }
        Some(observed)
    };
    template(q, &bound, observation.as_ref(), mode).map_err(failure)
}

fn check_exact_in(c: &super::Cached) -> Result<()> {
    let q = &c.response;
    let plan = &c.plan;
    let a = &plan.allocation;
    let settlements = super::exact_in_settlements(a, &a.route_amounts)?;
    let digest = settlements
        .as_ref()
        .map(|s| super::exact_in_settlement_hash(&plan.plan_hash, s))
        .transpose()?;
    if plan.snapshot != c.view.reference
        || q["kind"] != "EXACT_IN"
        || q["economicPolicyHash"] != plan.economic_policy_hash
        || q["sellAmount"] != json!(a.sell_amount)
        || q["routes"] != json!(a.routes)
        || q.get("routeSettlements") != settlements.as_ref()
        || q["routeSettlementHash"] != json!(digest)
    {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    Ok(())
}

fn check_exact_out(c: &exact_out::ExactOutCached) -> Result<()> {
    let q = &c.response;
    let plan = &c.plan;
    let a = &plan.allocation;
    let settlements = exact_out::route_settlements(a)?;
    if plan.snapshot != c.view.reference
        || q["kind"] != "EXACT_OUT"
        || q["economicPolicyHash"] != plan.economic_policy_hash
        || q["requiredSellAmount"] != json!(a.required_input)
        || q["buyAmount"] != json!(a.target_output)
        || q["inputBudget"] != json!(a.input_budget)
        || q["unusedInputBudget"] != json!(a.unused_input_budget)
        || q["maxSellAmount"] != json!(plan.max_sell_amount)
        || q["routes"] != json!(a.routes)
        || q["intermediateSurplus"] != json!(a.intermediate_surplus()?)
        || q["routeSettlements"] != settlements
        || q["routeSettlementHash"] != exact_out::settlement_hash(&plan.plan_hash, &settlements)?
    {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    Ok(())
}

fn mixed_template(cached: &Selection, executor: &Executor) -> Result<Value> {
    let q = cached.response();
    let ctx = cached.context();
    let view = cached.view();
    let (bound, surplus) = match cached {
        Selection::ExactIn(c) => {
            check_exact_in(c)?;
            let bound = lfj_v3::bind_exact_in(&c.plan, &view.pools, executor, now_ms())?;
            if q["routeSettlements"][0]["amounts"]
                != json!([bound.max_input, bound.mid_input, bound.expected_output])
                || q.get("intermediateSurplus").is_some()
                || q.get("outputSurplus").is_some()
            {
                return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
            }
            (bound, json!({}))
        }
        Selection::ExactOut(c) => {
            check_exact_out(c)?;
            let bound = lfj_v3::bind_exact_out(&c.plan, &view.pools, executor, now_ms())?;
            if q["outputSurplus"] != json!(bound.output_surplus) {
                return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
            }
            (bound, q["intermediateSurplus"].clone())
        }
    };
    if q["consumedIn"] != json!(bound.max_input)
        || q["grossBuyAmount"] != json!(bound.expected_output)
        || q["minBuyAmount"] != json!(bound.min_output)
        || q["refund"] != "0"
        || q["planHash"] != bound.plan_hash
        || q["snapshotRef"] != json!(view.reference)
        || q["quoteViewId"] != view.view_id
        || q["chainKey"] != CHAIN
    {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    let a = &bound.allowance;
    let approval = evm_approval::Requirement {
        token: a.token.clone(),
        owner: a.owner.clone(),
        spender: a.spender.clone(),
        input: a.amount.clone(),
    }
    .disclose(None, &bound.binding_hash, "QUOTE_PLAN");
    let mut result = json!({
        "quoteId":q["quoteId"], "quoteKind":q["kind"], "quoteViewId":q["quoteViewId"],
        "snapshotRef":q["snapshotRef"], "planHash":bound.plan_hash,
        "executionBindingHash":q["executionBindingHash"], "costsHash":q["executionBinding"]["costsHash"],
        "routeSettlementHash":q["routeSettlementHash"], "executionAdapterVersion":"xone-lfj-v3/1",
        "binding":bound, "bindingHash":bound.binding_hash, "transaction":bound.transaction,
        "intermediateSurplus":surplus, "intermediateSurplusRecipient":ctx.caller,
        "outputSurplus":bound.output_surplus, "recipient":ctx.recipient,
        "authority":"QUOTE_PLAN", "deploymentVerified":false, "callerApproval":approval,
        "callerBalance":{"owner":a.owner, "token":a.token, "requiredInput":a.amount,
            "status":"UNKNOWN", "observedBalance":null, "authority":"QUOTE_PLAN"},
        "executorFee":{"amount":"0","recipient":null},
        "verified":false, "ready":false, "productionReady":false, "independentExecutionVerified":false,
        "requiresSignature":true, "signed":false, "submitted":false,
        "blockers":["INDEPENDENT_EXECUTION_REQUIRED","DEPLOYMENT_UNVERIFIED","CALLER_BALANCE_REQUIRED",
            "CALLER_APPROVAL_REQUIRED","NATIVE_FEES_UNVERIFIED"]
    });
    result["buildHash"] = hash(&result)?.into();
    Ok(result)
}

fn bind(cached: &Selection, executor: &Executor) -> Result<BoundSwap> {
    let q = cached.response();
    let view = cached.view();
    let mismatch = || err("EXECUTION_ALLOCATION_MISMATCH");
    let bound = match cached {
        Selection::ExactIn(c) => {
            check_exact_in(c)?;
            lfj_single::bind_exact_in(&c.plan, &view.pools, executor, now_ms())?
        }
        Selection::ExactOut(c) => {
            check_exact_out(c)?;
            let bound = lfj_single::bind_exact_out(&c.plan, &view.pools, executor, now_ms())?;
            if q["outputSurplus"] != json!(bound.output_surplus) {
                return Err(mismatch());
            }
            bound
        }
    };
    if q["consumedIn"] != json!(bound.max_input)
        || q["grossBuyAmount"] != json!(bound.expected_output)
        || q["minBuyAmount"] != json!(bound.min_output)
        || q["refund"] != "0"
        || q["planHash"] != bound.plan_hash
        || q["snapshotRef"] != json!(view.reference)
        || q["quoteViewId"] != view.view_id
        || q["chainKey"] != CHAIN
    {
        return Err(mismatch());
    }
    Ok(bound)
}

fn template(
    q: &Value,
    bound: &BoundSwap,
    observation: Option<&LfjObservation>,
    mode: Mode<'_>,
) -> Result<Value> {
    let latest = mode.fees().is_some();
    let authority = if latest {
        "LATEST_BLOCK_RPC"
    } else if observation.is_some() {
        "FIXED_BLOCK_RPC"
    } else {
        "QUOTE_PLAN"
    };
    let a = &bound.allowance;
    let approval = evm_approval::Requirement {
        token: a.token.clone(),
        owner: a.owner.clone(),
        spender: a.spender.clone(),
        input: a.amount.clone(),
    }
    .disclose(
        observation.map(|o| &o.allowance),
        &bound.binding_hash,
        authority,
    );
    let balance = match observation {
        Some(o) if o.balance >= a.amount => "SUFFICIENT",
        Some(_) => "INSUFFICIENT",
        None => "UNKNOWN",
    };
    let mut blockers = vec!["INDEPENDENT_EXECUTION_REQUIRED"];
    if latest {
        blockers.push("PRE_SUBMISSION_RECHECK_REQUIRED");
    } else if observation.is_some() {
        blockers.push("LIVE_STATE_CHECK_REQUIRED");
    } else {
        blockers.push("DEPLOYMENT_UNVERIFIED");
    }
    if balance != "SUFFICIENT" {
        blockers.push("CALLER_BALANCE_REQUIRED");
    }
    if approval["status"] != "SUFFICIENT" {
        blockers.push("CALLER_APPROVAL_REQUIRED");
    }
    if !latest {
        blockers.push("NATIVE_FEES_UNVERIFIED");
    }
    let covers = observation.and_then(|o| {
        o.gas_estimate
            .as_ref()
            .map(|gas| o.native_balance >= gas.estimated_base_fee)
    });
    if covers == Some(false) {
        blockers.push("CALLER_NATIVE_BALANCE_REQUIRED");
    }
    let mut result = json!({
        "quoteId":q["quoteId"], "quoteKind":q["kind"], "quoteViewId":q["quoteViewId"],
        "snapshotRef":q["snapshotRef"], "planHash":bound.plan_hash,
        "executionBindingHash":q["executionBindingHash"], "costsHash":q["executionBinding"]["costsHash"],
        "routeSettlementHash":q["routeSettlementHash"], "executionAdapterVersion":"xone-lfj-single/1",
        "binding":bound, "bindingHash":bound.binding_hash, "transaction":bound.transaction,
        "authority":authority, "deploymentVerified":observation.is_some(), "callerApproval":approval,
        "callerBalance":{"owner":a.owner, "token":a.token, "requiredInput":a.amount,
            "status":balance, "observedBalance":observation.map(|o| &o.balance), "authority":authority},
        "executorFee":{"amount":"0","recipient":null},
        "verified":false, "ready":false, "productionReady":false, "independentExecutionVerified":false,
        "requiresSignature":true, "signed":false, "submitted":false,
        "blockers":blockers
    });
    if let Some(o) = observation {
        result["callerNativeBalance"] = json!(o.native_balance);
        if matches!(mode, Mode::Simulation) || latest {
            let funded = o.balance >= a.amount && o.allowance >= a.amount;
            let simulation = o.simulation.as_ref();
            let head = o
                .latest
                .as_ref()
                .ok_or_else(|| err("PREPARATION_SIMULATION_FAILED"))?;
            if simulation.is_some() != funded {
                return Err(err("PREPARATION_SIMULATION_FAILED"));
            }
            result["lfjSimulation"] = json!({
                "status": if funded { "SUCCEEDED" } else { "SKIPPED" },
                "reason": (!funded).then_some("INSUFFICIENT_FUNDING"),
                "blockHash":if latest { json!(head.hash) } else { q["snapshotRef"]["block"]["hash"].clone() },
                "spent":simulation.map(|s| &s.spent),
                "received":simulation.map(|s| &s.received),
                "gasEstimate":o.gas_estimate, "latest":o.latest,
                "nativeBalanceCoversBaseFee":covers,
            });
            if latest {
                let fees = o
                    .preflight
                    .as_ref()
                    .ok_or_else(|| err("PREPARATION_SIMULATION_FAILED"))?;
                if !funded || o.native_balance < fees.maximum_funding {
                    return Err(err("LFJ_FUNDING_REQUIRED"));
                }
                result["lfjSimulation"]["quoteBlockHash"] =
                    q["snapshotRef"]["block"]["hash"].clone();
                result["lfjSimulation"]["scope"] = json!("SINGLE_RPC_PINNED_LATEST");
                result["lfjFees"] = json!(fees);
                result["lfjFees"]["nativeBalanceCoversMaximum"] = json!(true);
                result["lfjFees"]["status"] = json!("ESTIMATED");
                if let Mode::Signed(request) = mode {
                    result["signedEnvelope"] = json!({
                        "transactionHash":request.transaction_hash, "signatureVerified":true,
                        "templateMatched":true, "scope":"LOCAL_TYPE_2_ENVELOPE",
                    });
                }
            }
        }
        result["buildHash"] = hash(&result)?.into();
    }
    Ok(result)
}
