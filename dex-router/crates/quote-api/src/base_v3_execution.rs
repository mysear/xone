//! Unsigned Base split and Slipstream templates with optional fixed-block RPC observations.
use super::evm_request::SignedRequest;
use super::{
    evm_approval, exact_out, failure, load_simulation_quote, local_simulation::Selection, now_ms,
    Api, HttpError,
};
use serde_json::{json, Value};
use std::time::Instant;
use xone_domain::{err, hash, Result};
use xone_execution_plan::base_v3_split::{self, BoundSwap, Executor};
use xone_execution_preparation::evm_rpc::{self, BaseSplitFees, BaseSplitObservation};

const BASE: &str = "evm:8453";

#[derive(Clone, Copy)]
pub(super) enum Mode<'a> {
    Template,
    Funding,
    Simulation(Option<&'a BaseSplitFees>),
    Signed(&'a SignedRequest),
}

#[derive(Clone, Copy)]
enum Adapter {
    Split,
    Slipstream,
}

fn adapter(cached: &Selection) -> Option<Adapter> {
    match cached {
        Selection::ExactIn(c) => match c.plan.allocation.routes.as_slice() {
            [a] if base_v3_split::matches_slipstream_route(&a.path.edges) => {
                Some(Adapter::Slipstream)
            }
            [a, b] if base_v3_split::matches_routes(&a.path.edges, &b.path.edges) => {
                Some(Adapter::Split)
            }
            _ => None,
        },
        Selection::ExactOut(c) => match c.plan.allocation.routes.as_slice() {
            [a] if base_v3_split::matches_slipstream_route(&a.edges) => Some(Adapter::Slipstream),
            [a, b] if base_v3_split::matches_routes(&a.edges, &b.edges) => Some(Adapter::Split),
            _ => None,
        },
    }
}

pub(super) async fn build(
    api: &Api,
    id: &str,
    deadline: Instant,
    mode: Mode<'_>,
) -> std::result::Result<Option<Value>, HttpError> {
    let config = &api.config.config;
    let split = config.api.base_v3_split_execution.get(BASE);
    let single = config.api.base_slipstream_execution.get(BASE);
    if split.is_none() && single.is_none() {
        return Ok(None);
    }
    let cached = load_simulation_quote(api, id)?;
    let Some(adapter) = adapter(&cached) else {
        return Ok(None);
    };
    let Some(executor) = (match adapter {
        Adapter::Split => split,
        Adapter::Slipstream => single,
    }) else {
        return Ok(None);
    };
    let ctx = cached.context();
    let view = cached.view();
    let quote = cached.response();
    if ctx.chain_key != BASE
        || quote.get("executionSelectionHash").is_some()
        || quote["verification"]["level"] != "INDICATIVE"
        || quote["verification"]["success"] != false
        || api
            .evm_simulation_for(BASE)
            .is_some_and(|backend| backend.has_op_source())
    {
        return Ok(None);
    }
    executor.validate().map_err(failure)?;
    if split.zip(single).is_some_and(|(a, b)| a.target == b.target)
        || !config
            .simulation
            .evm_allowed_targets(BASE)
            .contains(&executor.target)
    {
        return Err(failure(err("EXECUTION_ADAPTER_UNSUPPORTED")));
    }
    let executor = Executor {
        target: executor.target.clone(),
        code_sha256: executor.code_sha256.clone(),
    };
    let check = || -> Result<()> {
        let now = now_ms();
        if cached.expires() <= now || ctx.deadline_ms <= now {
            return Err(err("QUOTE_EXPIRED"));
        }
        api.check_view(view)?;
        api.check_quote_prices(quote)?;
        if api.replica.view(BASE)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        Ok(())
    };
    check().map_err(failure)?;
    let bound = api
        .replay_for_build(deadline, || bind(&cached, &executor, adapter))
        .map_err(failure)?;
    let observation = if matches!(mode, Mode::Template) {
        None
    } else {
        api.check_cached_state_policy(view, quote, deadline)
            .await
            .map_err(failure)?;
        let chain = config
            .chains
            .iter()
            .find(|c| c.key == BASE)
            .ok_or_else(|| failure(err("PREPARATION_RPC_NOT_CONFIGURED")))?;
        let [url] = chain.rpc_urls.as_slice() else {
            return Err(failure(err("PREPARATION_RPC_NOT_CONFIGURED")));
        };
        let _permit = api
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| failure(err("RATE_LIMITED")))?;
        let observed = if matches!(mode, Mode::Simulation(_) | Mode::Signed(_)) {
            let (input, output) = match &cached {
                Selection::ExactIn(c) => {
                    let a = &c.plan.allocation;
                    (&a.sell_amount, &a.gross_buy_amount)
                }
                Selection::ExactOut(c) => {
                    let a = &c.plan.allocation;
                    (&a.required_input, &a.target_output)
                }
            };
            if let Mode::Signed(request) = mode {
                let mismatch = || failure(err("BASE_V3_SPLIT_SIGNED_MISMATCH"));
                if request.binding_hash != bound.binding_hash {
                    return Err(mismatch());
                }
                let authenticate = match adapter {
                    Adapter::Split => xone_simulation::op_transaction::authenticate_base_split,
                    Adapter::Slipstream => {
                        xone_simulation::op_transaction::authenticate_base_slipstream
                    }
                };
                let (wire, unsigned) = authenticate(
                    &bound.transaction,
                    &request.fees,
                    &request.transaction_hash,
                    &request.signed_transaction,
                )
                .map_err(failure)?;
                let observed = evm_rpc::estimate_signed_base_v3_split(
                    url,
                    &chain.genesis_hash,
                    &view.reference,
                    &bound,
                    input,
                    output,
                    &request.fees,
                    &wire,
                    deadline,
                )
                .await
                .map_err(failure)?;
                if observed
                    .fees
                    .as_ref()
                    .is_none_or(|f| f.unsigned_transaction != unsigned)
                {
                    return Err(mismatch());
                }
                Ok(observed)
            } else if let Mode::Simulation(Some(fees)) = mode {
                evm_rpc::estimate_base_v3_split(
                    url,
                    &chain.genesis_hash,
                    &view.reference,
                    &bound,
                    input,
                    output,
                    fees,
                    deadline,
                )
                .await
            } else {
                evm_rpc::simulate_base_v3_split(
                    url,
                    &chain.genesis_hash,
                    &view.reference,
                    &bound,
                    input,
                    output,
                    deadline,
                )
                .await
            }
        } else {
            evm_rpc::observe_base_v3_split(
                url,
                &chain.genesis_hash,
                &view.reference,
                &bound,
                deadline,
            )
            .await
        };
        Some(observed.map_err(failure)?)
    };
    let response = template(quote, &bound, observation.as_ref(), mode, adapter).map_err(failure)?;
    api.check_cached_state_policy(view, quote, deadline)
        .await
        .map_err(failure)?;
    let current = load_simulation_quote(api, id)?;
    if current.plan_hash() != cached.plan_hash() || current.view().view_id != view.view_id {
        return Err(failure(err("SNAPSHOT_REORGED")));
    }
    check().map_err(failure)?;
    if let Mode::Signed(request) = mode {
        request
            .register(api, BASE, &response, deadline, check)
            .map_err(failure)?;
    }
    Ok(Some(response))
}

fn bind(cached: &Selection, executor: &Executor, adapter: Adapter) -> Result<BoundSwap> {
    let q = cached.response();
    let view = cached.view();
    let mismatch = || err("EXECUTION_ALLOCATION_MISMATCH");
    let (bound, settlements, digest) = match cached {
        Selection::ExactIn(c) => {
            let plan = &c.plan;
            let a = &plan.allocation;
            if plan.snapshot != view.reference
                || q["kind"] != "EXACT_IN"
                || q["economicPolicyHash"] != plan.economic_policy_hash
                || q["sellAmount"] != json!(a.sell_amount)
                || q["consumedIn"] != q["sellAmount"]
                || q["grossBuyAmount"] != json!(a.gross_buy_amount)
                || q["routes"] != json!(a.routes)
            {
                return Err(mismatch());
            }
            let binder = match adapter {
                Adapter::Split => base_v3_split::bind_exact_in,
                Adapter::Slipstream => base_v3_split::bind_slipstream_exact_in,
            };
            let bound = binder(plan, &view.pools, executor, now_ms())?;
            match (adapter, super::exact_in_settlements(a, &a.route_amounts)?) {
                (Adapter::Split, Some(settlements)) => {
                    let digest = super::exact_in_settlement_hash(&plan.plan_hash, &settlements)?;
                    (bound, settlements, Value::String(digest))
                }
                (Adapter::Slipstream, None)
                    if q.get("routeSettlements").is_none()
                        && q.get("routeSettlementHash").is_none() =>
                {
                    (bound, Value::Null, Value::Null)
                }
                _ => return Err(mismatch()),
            }
        }
        Selection::ExactOut(c) => {
            let plan = &c.plan;
            let a = &plan.allocation;
            if plan.snapshot != view.reference
                || q["kind"] != "EXACT_OUT"
                || q["economicPolicyHash"] != plan.economic_policy_hash
                || q["requiredSellAmount"] != json!(a.required_input)
                || q["consumedIn"] != q["requiredSellAmount"]
                || q["buyAmount"] != json!(a.target_output)
                || q["grossBuyAmount"] != q["buyAmount"]
                || q["inputBudget"] != json!(a.input_budget)
                || q["unusedInputBudget"] != json!(a.unused_input_budget)
                || q["outputSurplus"] != "0"
                || q["maxSellAmount"] != json!(plan.max_sell_amount)
                || q["routes"] != json!(a.routes)
            {
                return Err(mismatch());
            }
            let binder = match adapter {
                Adapter::Split => base_v3_split::bind_exact_out,
                Adapter::Slipstream => base_v3_split::bind_slipstream_exact_out,
            };
            let bound = binder(plan, &view.pools, executor, now_ms())?;
            let settlements = exact_out::route_settlements(a)?;
            let digest = exact_out::settlement_hash(&plan.plan_hash, &settlements)?;
            (bound, settlements, Value::String(digest))
        }
    };
    if q["routeSettlements"] != settlements
        || q["routeSettlementHash"] != digest
        || q["minBuyAmount"] != json!(bound.min_output)
        || q["refund"] != "0"
        || q["planHash"] != bound.plan_hash
        || q["snapshotRef"] != json!(view.reference)
        || q["quoteViewId"] != view.view_id
        || q["chainKey"] != BASE
    {
        return Err(mismatch());
    }
    Ok(bound)
}

// Signing can change the compressed transaction length in either direction.
fn needs_native_balance(unsigned_covered: bool, signed_maximum_covered: Option<bool>) -> bool {
    !signed_maximum_covered.unwrap_or(unsigned_covered)
}

fn template(
    q: &Value,
    bound: &BoundSwap,
    observed: Option<&BaseSplitObservation>,
    mode: Mode<'_>,
    adapter: Adapter,
) -> Result<Value> {
    let version = match adapter {
        Adapter::Split => "xone-base-v3-split/1",
        Adapter::Slipstream => "xone-base-slipstream/1",
    };
    let authority = if observed.is_some() {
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
        observed.map(|o| &o.allowance),
        &bound.binding_hash,
        authority,
    );
    let balance = match observed {
        Some(o) if o.balance >= a.amount => "SUFFICIENT",
        Some(_) => "INSUFFICIENT",
        None => "UNKNOWN",
    };
    let mut blockers = vec!["INDEPENDENT_EXECUTION_REQUIRED"];
    let mut signed_envelope = None;
    let op_fees = if matches!(mode, Mode::Simulation(Some(_)) | Mode::Signed(_)) {
        let estimate = observed
            .filter(|o| o.simulation.is_some() && o.gas_estimate.is_some())
            .and_then(|o| o.fees.as_ref())
            .ok_or_else(|| err("BASE_V3_SPLIT_SIMULATION_INCOMPLETE"))?;
        blockers.push("OP_FEES_UNVERIFIED");
        let signed_maximum_covered = if let Mode::Signed(request) = mode {
            let fees = observed
                .and_then(|o| o.signed_fees.as_ref())
                .ok_or_else(|| err("BASE_V3_SPLIT_SIMULATION_INCOMPLETE"))?;
            signed_envelope = Some(json!({
                "transactionHash":request.transaction_hash, "signatureVerified":true,
                "templateMatched":true, "feeModel":"JOVIAN", "feeStatus":"ESTIMATED",
                "feeAuthority":authority, "fees":fees,
            }));
            Some(fees.native_balance_covers_maximum)
        } else {
            None
        };
        if needs_native_balance(
            estimate.native_balance_covers_estimate,
            signed_maximum_covered,
        ) {
            blockers.push("CALLER_NATIVE_BALANCE_REQUIRED");
        }
        json!({"status":"ESTIMATED","authority":authority,"estimate":estimate})
    } else {
        blockers.push("OP_FEES_UNKNOWN");
        json!({"status":"UNKNOWN"})
    };
    blockers.push("LIVE_STATE_CHECK_REQUIRED");
    if observed.is_none() {
        blockers.push("DEPLOYMENT_UNVERIFIED");
    }
    if balance != "SUFFICIENT" {
        blockers.push("CALLER_BALANCE_REQUIRED");
    }
    if approval["status"] != "SUFFICIENT" {
        blockers.push("CALLER_ALLOWANCE_REQUIRED");
    }
    let mut result = json!({
        "quoteId":q["quoteId"], "quoteKind":q["kind"], "quoteViewId":q["quoteViewId"],
        "snapshotRef":q["snapshotRef"], "planHash":bound.plan_hash,
        "executionBindingHash":q["executionBindingHash"], "costsHash":q["executionBinding"]["costsHash"],
        "routeSettlementHash":q["routeSettlementHash"], "executionAdapterVersion":version,
        "binding":bound, "bindingHash":bound.binding_hash, "transaction":bound.transaction,
        "authority":authority, "deploymentVerified":observed.is_some(), "callerApproval":approval,
        "callerBalance":{"owner":a.owner, "token":a.token, "requiredInput":a.amount, "status":balance,
            "observedBalance":observed.map(|o| &o.balance), "authority":authority},
        "opFees":op_fees, "executorFee":{"amount":"0","recipient":null},
        "verified":false, "ready":false, "productionReady":false, "independentExecutionVerified":false,
        "requiresSignature":true, "signed":false, "submitted":false, "blockers":blockers,
    });
    if let Some(envelope) = signed_envelope {
        result["signedEnvelope"] = envelope;
        if matches!(mode, Mode::Signed(request) if request.persist_binding) {
            result["signedEnvelope"]["bindingPersisted"] = json!(true);
        }
    }
    if matches!(mode, Mode::Simulation(_) | Mode::Signed(_)) {
        let o = observed.ok_or_else(|| err("BASE_V3_SPLIT_SIMULATION_INCOMPLETE"))?;
        let simulation = o.simulation.as_ref();
        let funded = o.balance >= a.amount && o.allowance >= a.amount;
        if o.latest.is_none() || simulation.is_some() != funded {
            return Err(err("BASE_V3_SPLIT_SIMULATION_INCOMPLETE"));
        }
        result["baseSimulation"] = json!({
            "status": if funded { "SUCCEEDED" } else { "SKIPPED" },
            "reason": (!funded).then_some("INSUFFICIENT_FUNDING"),
            "blockHash": q["snapshotRef"]["block"]["hash"],
            "spent": simulation.map(|s| &s.spent),
            "received": simulation.map(|s| &s.received),
            "gasEstimate": o.gas_estimate,
            "latest": o.latest,
        });
    }
    result["buildHash"] = hash(&result)?.into();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::BuildRequest;
    use super::needs_native_balance;

    #[test]
    fn signed_maximum_supersedes_unsigned_estimate_for_funding() {
        assert!(!needs_native_balance(false, Some(true)));
        assert!(needs_native_balance(true, Some(false)));
        assert!(needs_native_balance(false, None));
        assert!(!needs_native_balance(true, None));
    }

    #[test]
    fn signed_request_requires_unambiguous_objects() {
        let valid = r#"{"checkBaseSigned":{"fees":{"gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"},"bindingHash":"binding","transactionHash":"hash","signedTransaction":"wire"}}"#;
        assert!(serde_json::from_str::<BuildRequest>(valid)
            .unwrap()
            .check_base_signed
            .is_some());
        for invalid in [
            r#"{"checkBaseSigned":null}"#.to_owned(),
            r#"{"checkBaseSigned":[{"gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"},"binding","hash","wire"]}"#.to_owned(),
            valid.replace(r#"{"gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"}"#, r#"["600000","7","5"]"#),
            valid.replace(r#""binding""#, r#""binding","bindingHash":"other""#),
            valid.replace(r#""600000""#, r#""600000","gasLimit":"700000""#),
            valid.replace(r#""wire""#, r#""wire","unexpected":true"#),
        ] {
            assert!(serde_json::from_str::<BuildRequest>(&invalid).is_err());
        }
    }
}
