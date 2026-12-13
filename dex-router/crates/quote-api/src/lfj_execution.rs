//! Unsigned, fixed-input LFJ calls. No wallet, deployment or fee observation.
use super::{
    evm_approval, exact_out, failure, load_simulation_quote, local_simulation::Selection, now_ms,
    Api, HttpError,
};
use serde_json::{json, Value};
use std::time::Instant;
use xone_domain::{err, Result};
use xone_execution_plan::lfj_single::{self, BoundSwap, Executor};

const CHAIN: &str = "evm:43114";

fn matches_route(cached: &Selection) -> bool {
    match cached {
        Selection::ExactIn(c) => matches!(c.plan.allocation.routes.as_slice(),
            [r] if lfj_single::matches_route(&r.path.edges)),
        Selection::ExactOut(c) => matches!(c.plan.allocation.routes.as_slice(),
            [r] if lfj_single::matches_route(&r.edges)),
    }
}

pub(super) async fn build(
    api: &Api,
    id: &str,
    deadline: Instant,
) -> std::result::Result<Option<Value>, HttpError> {
    let config = &api.config.config;
    let Some(executor) = config.api.lfj_single_execution.get(CHAIN) else {
        return Ok(None);
    };
    let cached = load_simulation_quote(api, id)?;
    let ctx = cached.context();
    let view = cached.view();
    let q = cached.response();
    if ctx.chain_key != CHAIN
        || !matches_route(&cached)
        || q.get("executionSelectionHash").is_some()
        || q["verification"]["level"] != "INDICATIVE"
        || q["verification"]["success"] != false
    {
        return Ok(None);
    }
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
        api.check_view(view)?;
        api.check_quote_prices(q)?;
        if api.replica.view(CHAIN)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    };
    check().map_err(failure)?;
    let bound = bind(
        &cached,
        &Executor {
            target: executor.target.clone(),
            code_sha256: executor.code_sha256.clone(),
        },
    )
    .map_err(failure)?;
    api.check_cached_state_policy(view, q, deadline)
        .await
        .map_err(failure)?;
    let current = load_simulation_quote(api, id)?;
    if current.plan_hash() != cached.plan_hash() || current.view().view_id != view.view_id {
        return Err(failure(err("SNAPSHOT_REORGED")));
    }
    check().map_err(failure)?;
    Ok(Some(template(q, &bound)))
}

fn bind(cached: &Selection, executor: &Executor) -> Result<BoundSwap> {
    let q = cached.response();
    let view = cached.view();
    let mismatch = || err("EXECUTION_ALLOCATION_MISMATCH");
    let bound = match cached {
        Selection::ExactIn(c) => {
            let plan = &c.plan;
            let a = &plan.allocation;
            let settlements = super::exact_in_settlements(a, &a.route_amounts)?;
            let digest = settlements
                .as_ref()
                .map(|s| super::exact_in_settlement_hash(&plan.plan_hash, s))
                .transpose()?;
            if plan.snapshot != view.reference
                || q["kind"] != "EXACT_IN"
                || q["economicPolicyHash"] != plan.economic_policy_hash
                || q["sellAmount"] != json!(a.sell_amount)
                || q["routes"] != json!(a.routes)
                || q.get("routeSettlements") != settlements.as_ref()
                || q["routeSettlementHash"] != json!(digest)
            {
                return Err(mismatch());
            }
            lfj_single::bind_exact_in(plan, &view.pools, executor, now_ms())?
        }
        Selection::ExactOut(c) => {
            let plan = &c.plan;
            let a = &plan.allocation;
            let settlements = exact_out::route_settlements(a)?;
            if plan.snapshot != view.reference
                || q["kind"] != "EXACT_OUT"
                || q["economicPolicyHash"] != plan.economic_policy_hash
                || q["requiredSellAmount"] != json!(a.required_input)
                || q["buyAmount"] != json!(a.target_output)
                || q["inputBudget"] != json!(a.input_budget)
                || q["unusedInputBudget"] != json!(a.unused_input_budget)
                || q["maxSellAmount"] != json!(plan.max_sell_amount)
                || q["routes"] != json!(a.routes)
                || q["routeSettlements"] != settlements
                || q["routeSettlementHash"]
                    != exact_out::settlement_hash(&plan.plan_hash, &settlements)?
            {
                return Err(mismatch());
            }
            let bound = lfj_single::bind_exact_out(plan, &view.pools, executor, now_ms())?;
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

fn template(q: &Value, bound: &BoundSwap) -> Value {
    let a = &bound.allowance;
    let approval = evm_approval::Requirement {
        token: a.token.clone(),
        owner: a.owner.clone(),
        spender: a.spender.clone(),
        input: a.amount.clone(),
    }
    .disclose(None, &bound.binding_hash, "QUOTE_PLAN");
    json!({
        "quoteId":q["quoteId"], "quoteKind":q["kind"], "quoteViewId":q["quoteViewId"],
        "snapshotRef":q["snapshotRef"], "planHash":bound.plan_hash,
        "executionBindingHash":q["executionBindingHash"], "costsHash":q["executionBinding"]["costsHash"],
        "routeSettlementHash":q["routeSettlementHash"], "executionAdapterVersion":"xone-lfj-single/1",
        "binding":bound, "bindingHash":bound.binding_hash, "transaction":bound.transaction,
        "authority":"QUOTE_PLAN", "deploymentVerified":false, "callerApproval":approval,
        "callerBalance":{"owner":a.owner, "token":a.token, "requiredInput":a.amount,
            "status":"UNKNOWN", "observedBalance":null, "authority":"QUOTE_PLAN"},
        "executorFee":{"amount":"0","recipient":null},
        "verified":false, "ready":false, "productionReady":false, "independentExecutionVerified":false,
        "requiresSignature":true, "signed":false, "submitted":false,
        "blockers":["INDEPENDENT_EXECUTION_REQUIRED","DEPLOYMENT_UNVERIFIED",
            "CALLER_BALANCE_REQUIRED","CALLER_APPROVAL_REQUIRED","NATIVE_FEES_UNVERIFIED"]
    })
}
