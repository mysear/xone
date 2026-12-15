//! Commit the *selected* quote, which need not be the ordered basis plan.
//! The pool adapter is the version in the immutable protocol view. It does
//! not assert a transaction encoder, a deployed executor or execution readiness.
use super::{candidate_costs, quote_verification, Context, QuoteView};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use xone_domain::{err, hash, Result};

fn mismatch() -> xone_domain::Error {
    err("QUOTE_EXECUTION_BINDING_MISMATCH")
}

// The execution binding covers the selected fees. The ranking also retains
// the simulation result, whose calldata and source must still agree with them.
pub(super) fn check_arbitrum_estimate(q: &Value) -> Result<()> {
    let costs = &q["costs"];
    let ranking = &q["quality"]["costRanking"];
    let estimate = &costs["arbitrumFeeEstimate"];
    if estimate.is_null() {
        if ranking["costAdjustmentApplied"] == true
            || costs["chainFeeCompleteness"] == crate::arbitrum_fee::SCOPE
        {
            return Err(mismatch());
        }
        return Ok(());
    }
    let anchor = &estimate["anchor"];
    let block = &q["snapshotRef"]["block"];
    if anchor["chain_key"] != q["chainKey"]
        || anchor["block_hash"] != block["hash"]
        || anchor["parent_hash"] != block["parent_hash"]
        || anchor["block_number"] != block["number_or_slot"]
        || anchor["timestamp"].as_u64().and_then(|s| s.checked_mul(1000)) != block["timestamp_ms"].as_u64()
        || estimate["configHash"] != q["economicPolicyHash"]
        || estimate["bindingHash"] != costs["bindingHash"]
        || costs["chainFeeCompleteness"] != crate::arbitrum_fee::SCOPE
        || ranking["chainFeeCompleteness"] != crate::arbitrum_fee::SCOPE
    {
        return Err(mismatch());
    }
    if q["executionSelectionHash"].is_string() {
        if ranking["executionSelection"]["arbitrumFeeEstimateHash"] != hash(estimate)? {
            return Err(mismatch());
        }
    } else {
        let execution = &ranking["selectedExecution"];
        let debit = crate::arbitrum_fee::audited_debit(execution)?.ok_or_else(mismatch)?;
        if execution["costs"]["arbitrumFeeEstimate"] != *estimate
            || execution["costs"]["l1DataNative"] != costs["l1DataNative"]
            || debit.to_string() != costs["estimatedPayerNetNativeDebit"]
        {
            return Err(mismatch());
        }
    }
    Ok(())
}

fn manifest(view: &QuoteView, context: &Context, q: &Value) -> Result<Value> {
    if context.chain_key == "evm:42161" {
        check_arbitrum_estimate(q)?;
    }
    let exact_out = match q["kind"].as_str() {
        Some("EXACT_IN") => false,
        Some("EXACT_OUT") => true,
        _ => return Err(mismatch()),
    };
    if q["snapshotRef"] != json!(view.reference)
        || q["quoteViewId"] != view.view_id
        || q["chainKey"] != context.chain_key
        || context.chain_key != view.reference.block.chain_key
        || q["validity"]["expiresAtMs"] != context.deadline_ms
        || !q["costs"].is_object()
        || exact_out != q["maxSellAmount"].is_string()
    {
        return Err(mismatch());
    }

    let shared = q.get("executionSelectionHash").is_some();
    candidate_costs::verify_ordered_baseline(q, context)?;
    if shared {
        candidate_costs::verify_shared_baseline(q, context)?;
        let choice = &q["quality"]["costRanking"]["executionSelection"];
        if q["routes"] != choice["steps"]
            || q["routeKind"] != choice["kind"]
            || q["consumedIn"] != choice["input"]
            || q["grossBuyAmount"] != choice["output"]
            || q["minBuyAmount"] != choice["minBuyAmount"]
            || (exact_out && q["maxSellAmount"] != choice["maxSellAmount"])
            || q["refund"] != "0"
        {
            return Err(mismatch());
        }
    }
    let mut steps = Vec::new();
    let mut pools = Vec::new();
    let mut protocols = Vec::new();
    let mut views = BTreeMap::new();
    for (route_index, route) in q["routes"]
        .as_array()
        .ok_or_else(mismatch)?
        .iter()
        .enumerate()
    {
        let path = if exact_out || shared {
            route
        } else {
            &route["path"]
        };
        let edges = path["edges"]
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or_else(mismatch)?;
        for (hop_index, edge) in edges.iter().enumerate() {
            let id = edge["pool_id"].as_str().ok_or_else(mismatch)?;
            let pool = view
                .graph
                .pool_position(id)
                .and_then(|i| view.pools.get(i))
                .filter(|p| {
                    p.pool_id == id
                        && p.chain_key == context.chain_key
                        && edge["protocol"] == p.protocol
                        && !p.adapter_version.is_empty()
                })
                .ok_or_else(mismatch)?;
            let key = format!("{}@{}", pool.protocol, pool.adapter_version);
            let protocol = view.protocol_views.get(&key).ok_or_else(mismatch)?;
            if !pools.contains(&id) {
                if !protocol.is_valid()
                    || protocol
                        .available_pool_ids
                        .binary_search_by(|pool_id| pool_id.as_str().cmp(id))
                        .is_err()
                {
                    return Err(err("QUOTE_STATE_CHANGED"));
                }
                pools.push(id);
                if !protocols.contains(&pool.protocol.as_str()) {
                    protocols.push(pool.protocol.as_str());
                }
                views.insert(key, &protocol.view_id);
            }
            steps.push(json!({
                "routeIndex":route_index, "hopIndex":hop_index, "poolId":id,
                "protocol":pool.protocol, "adapterVersion":pool.adapter_version,
                "protocolViewId":protocol.view_id
            }));
        }
    }
    if steps.is_empty() || q["protocolViewIds"] != json!(views) {
        return Err(mismatch());
    }
    // Keep response-time observations out of the commitment. Both digests
    // cover the original wire values, including DAG dependencies and any
    // unpriced fees; a missing fee destination is never inferred.
    Ok(json!({
        "version":"xone-execution-binding/1", "chainKey":context.chain_key,
        "mode":q["kind"], "planHash":q["planHash"], "executionSelectionHash":q["executionSelectionHash"],
        "requestHash":q["requestHash"], "quoteViewId":view.view_id, "expiresAtMs":context.deadline_ms,
        "caller":context.caller, "recipient":context.recipient,
        "sellToken":context.sell_token, "buyToken":context.buy_token,
        "consumedIn":q["consumedIn"], "grossBuyAmount":q["grossBuyAmount"],
        "minBuyAmount":q["minBuyAmount"], "maxSellAmount":q["maxSellAmount"], "refund":q["refund"],
        "allowedProtocols":protocols, "touchedPoolIds":pools, "steps":steps,
        "routesHash":hash(&q["routes"])?, "costsHash":hash(&q["costs"])?,
    }))
}

pub(super) fn publish(view: &QuoteView, context: &Context, q: &mut Value) -> Result<()> {
    let binding = manifest(view, context, q)?;
    q["executionBindingHash"] = hash(&binding)?.into();
    q["executionBinding"] = binding;
    Ok(())
}

pub(super) fn verify(
    id: &str,
    view: &QuoteView,
    context: &Context,
    plan_hash: &str,
    q: &Value,
) -> Result<()> {
    if !view.is_valid() {
        return Err(err("SNAPSHOT_REORGED"));
    }
    if q["quoteId"] != id
        || q["executionBinding"] != manifest(view, context, q)?
        || q["executionBindingHash"] != hash(&q["executionBinding"])?
    {
        return Err(mismatch());
    }
    // Recheck against the cache key, not merely a self-consistent digest in
    // the stored response. The selected cost and verification evidence also
    // form part of that key.
    let mut identity = json!({
        "plan_hash":plan_hash, "expires":context.deadline_ms, "request_hash":q["requestHash"]
    });
    candidate_costs::bind_solana_fee(&mut identity, q["quality"].get("costRanking"))?;
    if quote_verification::quote_id(identity, q)? != id {
        return Err(mismatch());
    }
    Ok(())
}
