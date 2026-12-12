//! Reproduce a fixed FAST quote from its archived pools and ordered commitment.
//! This does not attest wallet balances, execution adapters or signatures.
use super::{install, Check};
use serde_json::{json, Value};
use xone_domain::{hash, Amount};
use xone_execution_plan::{exact_out, Context, Plan};
use xone_optimizer::exact_out::{evaluate_allocation, ExactOutProposal};
use xone_quote_api::{ExactOutRequest, QuoteRequest};
use xone_routing::Funds;

fn digest(value: &Value) -> Check<String> {
    hash(value).map_err(|e| e.0)
}

// Rebuild the ordered binding from replayed plan edges and the installed bank,
// independently of the Router's binding builder. Repeated pools keep every step.
fn check_execution_binding(
    view: &xone_state_replica::QuoteView,
    context: &Context,
    q: &Value,
    plan: &Value,
) -> Check<String> {
    let routes = &plan["allocation"]["routes"];
    let mut steps = Vec::new();
    let mut protocols = Vec::new();
    let mut touched = Vec::new();
    for (i, route) in routes
        .as_array()
        .ok_or("missing plan routes")?
        .iter()
        .enumerate()
    {
        let path = route.get("path").unwrap_or(route);
        for (j, edge) in path["edges"]
            .as_array()
            .ok_or("missing plan edges")?
            .iter()
            .enumerate()
        {
            let pool = view
                .pools
                .iter()
                .find(|p| edge["pool_id"] == p.pool_id && edge["protocol"] == p.protocol)
                .ok_or("missing plan pool")?;
            let key = format!("{}@{}", pool.protocol, pool.adapter_version);
            let protocol = view
                .protocol_views
                .get(&key)
                .ok_or("missing protocol view")?;
            if !protocols.contains(&pool.protocol) {
                protocols.push(pool.protocol.clone());
            }
            if !touched.contains(&pool.pool_id) {
                touched.push(pool.pool_id.clone());
            }
            steps.push(json!({
                "routeIndex":i, "hopIndex":j, "poolId":pool.pool_id,
                "protocol":pool.protocol, "adapterVersion":pool.adapter_version,
                "protocolViewId":protocol.view_id
            }));
        }
    }
    let binding = json!({
        "version":"xone-execution-binding/1", "chainKey":context.chain_key, "mode":q["kind"],
        "planHash":plan["plan_hash"], "executionSelectionHash":null, "requestHash":q["requestHash"],
        "quoteViewId":view.view_id, "expiresAtMs":context.deadline_ms,
        "caller":context.caller, "recipient":context.recipient,
        "sellToken":context.sell_token, "buyToken":context.buy_token,
        "consumedIn":q["consumedIn"], "grossBuyAmount":q["grossBuyAmount"],
        "minBuyAmount":plan["min_buy_amount"], "maxSellAmount":plan["max_sell_amount"],
        "refund":"0", "allowedProtocols":protocols, "touchedPoolIds":touched, "steps":steps,
        "routesHash":digest(routes)?, "costsHash":digest(&q["costs"])?
    });
    let commitment = digest(&binding)?;
    if q["executionBinding"] != binding || q["executionBindingHash"] != commitment {
        return Err("ordered execution binding mismatch".into());
    }
    Ok(commitment)
}

pub fn check(request: &Value, q: &Value, snapshot: &Value, plan: &Value) -> Check<()> {
    let api = install(
        snapshot,
        request["chainKey"]
            .as_str()
            .is_some_and(|k| k.starts_with("solana:")),
    )?;
    check_with_api(&api, request, q, plan)
}

pub(super) fn check_with_api(
    api: &xone_quote_api::Api,
    request: &Value,
    q: &Value,
    plan: &Value,
) -> Check<()> {
    let context: Context =
        serde_json::from_value(plan["context"].clone()).map_err(|e| e.to_string())?;
    if context.caller.is_empty()
        || context.recipient.is_empty()
        || request["chainKey"] != context.chain_key
        || request["sellToken"] != context.sell_token
        || request["buyToken"] != context.buy_token
        || request["caller"] != context.caller
        || request["recipient"] != context.recipient
        || request["slippageBps"] != context.slippage_bps
        || request["verification"] != "FAST"
        || q["kind"] != request["kind"]
        || q["chainKey"] != context.chain_key
        || q["validity"]["expiresAtMs"] != context.deadline_ms
        || q["estimateOnly"] == true
        || q.get("executionSelectionHash").is_some()
        || q["quality"]["orderedExecutionAvailable"] == false
    {
        return Err("ordered quote context mismatch".into());
    }
    let view = api.replica.view(&context.chain_key).map_err(|e| e.0)?;
    let policy = &api.config.economic_hash;
    let reference = &view.reference;
    if plan["snapshot"] != json!(reference)
        || q["snapshotRef"] != plan["snapshot"]
        || q["quoteViewId"] != view.view_id
        || q["graphVersion"] != view.graph_version
        || q["validity"]["canonicalEpoch"] != reference.canonical_epoch
        || context.deadline_ms <= reference.block.timestamp_ms
        || plan["economic_policy_hash"] != policy.as_str()
        || q["economicPolicyHash"] != policy.as_str()
        || q["planHash"] != plan["plan_hash"]
        || q["minBuyAmount"] != plan["min_buy_amount"]
        || q["routes"] != plan["allocation"]["routes"]
        || q["refund"] != "0"
    {
        return Err("plan, quote or view mismatch".into());
    }
    let funds = Funds {
        sender: &context.caller,
        recipient: &context.recipient,
    };
    let mut settlements = Vec::new();
    let mut pool_ids = Vec::new();
    let (normalized, engine, strategy, domain) = match request["kind"].as_str() {
        Some("EXACT_IN") => {
            let req: QuoteRequest =
                serde_json::from_value(request.clone()).map_err(|e| e.to_string())?;
            let p: Plan = serde_json::from_value(plan.clone()).map_err(|e| e.to_string())?;
            xone_execution_plan::verify_plan_hash(&p).map_err(|e| e.0)?;
            let replay = xone_optimizer::evaluate_allocation_with_funds(
                &view.pools,
                &p.allocation.routes,
                &Amount::zero(),
                funds,
            )
            .map_err(|e| e.0)?;
            if json!(p) != *plan
                || json!(replay) != plan["allocation"]
                || replay.sell_amount != req.sell_amount
                || q["sellAmount"] != request["sellAmount"]
                || q["consumedIn"] != request["sellAmount"]
                || q["grossBuyAmount"] != replay.gross_buy_amount.to_string()
            {
                return Err("ExactIn replay mismatch".into());
            }
            for route in &replay.routes {
                pool_ids.extend(route.path.edges.iter().map(|e| e.pool_id.clone()));
            }
            for (i, trace) in replay.route_amounts.iter().enumerate() {
                if !trace.intermediate_transfer_fees.is_empty() {
                    return Err("unexpected intermediate transfer fee".into());
                }
                settlements.push(json!({"routeIndex":i,"tokens":replay.routes[i].path.tokens,
                    "amounts":trace.amounts,"amountUnits":trace.amount_units}));
            }
            (
                json!(req),
                "xone-router/0.1",
                xone_routing::EXACT_IN_SEARCH_STRATEGY,
                "exact-in-route-settlement/v1",
            )
        }
        Some("EXACT_OUT") => {
            let req: ExactOutRequest =
                serde_json::from_value(request.clone()).map_err(|e| e.to_string())?;
            let p: exact_out::ExactOutPlan =
                serde_json::from_value(plan.clone()).map_err(|e| e.to_string())?;
            exact_out::verify(&p).map_err(|e| e.0)?;
            let proposals = p
                .allocation
                .routes
                .iter()
                .map(|route| ExactOutProposal {
                    edges: route.edges.clone(),
                    amount_out: route.output_target().clone(),
                })
                .collect::<Vec<_>>();
            let replay = evaluate_allocation(
                &view.pools,
                &proposals,
                &req.buy_amount,
                &req.max_sell_amount,
                funds,
            )
            .map_err(|e| e.0)?;
            if json!(p) != *plan
                || json!(replay) != plan["allocation"]
                || q["inputBudget"] != request["maxSellAmount"]
                || q["unusedInputBudget"] != replay.unused_input_budget.to_string()
                || q["maxSellAmount"] != p.max_sell_amount.to_string()
                || q["consumedIn"] != replay.required_input.to_string()
                || q["requiredSellAmount"] != q["consumedIn"]
                || q["buyAmount"] != request["buyAmount"]
                || q["grossBuyAmount"] != request["buyAmount"]
                || q["outputSurplus"] != "0"
                || q["intermediateSurplus"] != json!({})
            {
                return Err("ExactOut replay mismatch".into());
            }
            // These fixed vectors settle token atoms without transfer fees or surplus.
            for (i, route) in replay.routes.iter().enumerate() {
                if !route.intermediate_surplus.is_empty()
                    || !route.intermediate_transfer_fees.is_empty()
                    || route.amount_out != *route.output_target()
                {
                    return Err("unexpected ExactOut settlement".into());
                }
                let mut hops = Vec::new();
                for (j, edge) in route.edges.iter().enumerate() {
                    pool_ids.push(edge.pool_id.clone());
                    let mut hop = json!({"poolId":edge.pool_id,"tokenIn":route.tokens[j],"tokenOut":route.tokens[j+1],
                        "amountIn":route.amounts[j],"amountDelivered":route.amounts[j+1],
                        "inputUnit":"token-atom","outputUnit":"token-atom"});
                    if j + 1 < route.edges.len() {
                        hop["nextHopInput"] = json!(route.amounts[j + 1]);
                        hop["intermediateSurplus"] = json!("0");
                    }
                    hops.push(hop);
                }
                settlements.push(json!({"routeIndex":i,"targetOutput":route.output_target(),"outputSurplus":"0","hops":hops}));
            }
            (
                json!(req),
                exact_out::ENGINE,
                xone_routing::exact_out::SEARCH_STRATEGY,
                "exact-out-route-settlement/v1",
            )
        }
        _ => return Err("unexpected request kind".into()),
    };
    let bindings = view
        .protocol_bindings(pool_ids.iter().map(String::as_str))
        .map_err(|e| e.0)?;
    let limits = &q["searchPolicyLimits"];
    let search = digest(
        &json!({"version":limits["policyVersion"],"economicPolicyHash":policy,
        "limits":limits,"exactInStrategy":xone_routing::EXACT_IN_SEARCH_STRATEGY,
        "exactOutStrategy":xone_routing::exact_out::SEARCH_STRATEGY}),
    )?;
    let request_hash = digest(
        &json!({"request":normalized,"view_id":view.view_id,"policy":policy,
        "engine":engine,"candidate_search":strategy,"search_policy_hash":search}),
    )?;
    if q["protocolViewIds"] != json!(bindings)
        || q["engineVersion"] != engine
        || q["searchPolicyHash"] != search
        || q["requestHash"] != request_hash
    {
        return Err("request or search policy mismatch".into());
    }
    let binding_hash = check_execution_binding(&view, &context, q, plan)?;
    let mut identity = json!({"request_hash":request_hash,"plan_hash":q["planHash"],"expires":context.deadline_ms,
        "execution_binding_hash":binding_hash});
    if settlements.is_empty() {
        if q.get("routeSettlements").is_some() || q.get("routeSettlementHash").is_some() {
            return Err("unexpected settlement".into());
        }
    } else {
        let settlement_hash = digest(&json!([domain, q["planHash"], settlements]))?;
        if q["routeSettlements"] != json!(settlements)
            || q["routeSettlementHash"] != settlement_hash
        {
            return Err("ordered settlement mismatch".into());
        }
        identity["route_settlement_hash"] = settlement_hash.into();
    }
    let prefix = if q["kind"] == "EXACT_OUT" { "xo-" } else { "" };
    if q["quoteId"] != format!("{prefix}{}", digest(&identity)?) {
        return Err("quote ID mismatch".into());
    }
    Ok(())
}

#[path = "../support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

#[tokio::test]
async fn ordered_evidence_rejects_changed_context_limits_and_settlement() {
    let mut snapshot: xone_domain::Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.pools.truncate(1);
    let address = |n: u64| format!("0x{n:040x}");
    snapshot.pools[0].token0 = address(31);
    snapshot.pools[0].token1 = address(32);
    bound_v2_snapshot::bind(&mut snapshot);
    let body = json!(snapshot);
    let api = install(&body, false).unwrap();
    let req = json!({"chainKey":"evm:31337","kind":"EXACT_OUT","caller":address(51),
        "recipient":address(52),"sellToken":address(31),"buyToken":address(32),
        "buyAmount":"100","maxSellAmount":"1000","slippageBps":50,"verification":"FAST"});
    let q = api
        .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
        .await
        .unwrap();
    let plan = super::Replay::plan(&api, &q).await.unwrap();
    check(&req, &q, &body, &plan).unwrap();
    for (path, altered) in [
        ("/quoteId", json!("wrong")),
        ("/unusedInputBudget", json!("0")),
        ("/routeSettlements/0/hops/0/amountDelivered", json!("101")),
        ("/searchPolicyLimits/maxHops", json!(0)),
        ("/validity/expiresAtMs", json!(1)),
        ("/costs/gasNative", json!("1")),
        ("/executionBindingHash", json!("wrong")),
    ] {
        let mut forged = q.clone();
        *forged.pointer_mut(path).unwrap() = altered;
        assert!(check(&req, &forged, &body, &plan).is_err(), "{path}");
    }
    // Recompute both hashes to exercise bank and context validation even
    // when the altered quote remains internally consistent.
    for field in [
        "/steps/0/adapterVersion",
        "/steps/0/protocolViewId",
        "/recipient",
        "/costsHash",
    ] {
        let mut forged = q.clone();
        *forged["executionBinding"].pointer_mut(field).unwrap() = json!("wrong");
        forged["executionBindingHash"] = digest(&forged["executionBinding"]).unwrap().into();
        let identity = json!({
            "request_hash":q["requestHash"], "plan_hash":q["planHash"],
            "expires":q["validity"]["expiresAtMs"], "route_settlement_hash":q["routeSettlementHash"],
            "execution_binding_hash":forged["executionBindingHash"]
        });
        forged["quoteId"] = format!("xo-{}", digest(&identity).unwrap()).into();
        assert_eq!(
            check(&req, &forged, &body, &plan).unwrap_err(),
            "ordered execution binding mismatch"
        );
    }
    let mut forged = plan.clone();
    forged["context"]["recipient"] = json!(address(53));
    assert!(check(&req, &q, &body, &forged).is_err());
    let mut changed = body.clone();
    changed["pools"][0]["reserve1"] = json!("1");
    assert!(check(&req, &q, &changed, &plan).is_err());
}
