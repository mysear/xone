use super::*;
use xone_protocol_math::capabilities::ProtocolCapabilities;
use xone_routing::exact_out::{funded_combination_pool, missing_funded_state};

impl Api {
    /// Both discovery endpoints expose the same local head, including a
    /// diagnostic (non-quotable) view when a chain has been fenced.
    pub(super) fn diagnostic_chain(&self, chain: &str) -> (Option<Arc<QuoteView>>, bool) {
        let view = self.replica.diagnostic_view(chain).ok();
        let ready = view
            .as_ref()
            .is_some_and(|v| !v.graph.adjacency.is_empty() && self.check_view(v).is_ok());
        (view, ready)
    }
}

/// Keep the chain overview proportional to protocol count. Pool IDs,
/// directions and per-pool prerequisites are available via /v1/quote-options.
pub(super) async fn chains(
    State(api): State<Api>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, HttpError> {
    let admission = api.admit_catalog(&headers)?;
    let mut chains = Vec::new();
    for configured in &api.config.config.chains {
        if !admission.allows_chain(&configured.key) {
            continue;
        }
        let (view, ready) = api.diagnostic_chain(&configured.key);
        let view = view.as_deref();
        if !admission.is_admin() && !view.is_some_and(|v| admission.allows_source(&v.source)) {
            continue;
        }
        let mut protocols = Vec::new();
        if let Some(v) = view {
            for p in v.protocol_views.values() {
                let valid = ready && p.is_valid();
                protocols.push(json!({
                    "protocol": p.protocol,
                    "adapterVersion": p.adapter_version,
                    "viewId": p.view_id,
                    "parentViewId": p.parent_view_id,
                    "poolCount": p.pool_ids.len(),
                    "availablePoolCount": if valid { p.available_pool_ids.len() } else { 0 },
                    "valid": valid,
                    "ready": valid && !p.available_pool_ids.is_empty(),
                    "capabilities": p.capabilities,
                }));
            }
        }
        // SnapshotRef contains no independent confirmation or finality witness.
        chains.push(json!({
            "chainKey": configured.key,
            "ownerService": configured.owner_service,
            "ready": ready,
            "headScope": "LOCAL_QUOTE_VIEW",
            "head": view.map(|v| &v.reference.block),
            "configuredConfirmationTag": configured.confirmation_tag,
            "finality": "UNKNOWN",
            "snapshotRef": view.map(|v| &v.reference),
            "viewId": view.map(|v| &v.view_id),
            "graphVersion": view.map(|v| v.graph_version),
            "poolCount": view.map_or(0, |v| v.pools.len()),
            "protocolViews": protocols,
        }));
    }
    Ok(Json(json!({ "chains": chains })))
}

pub(super) fn combination_eligibility(
    pool: &Pool,
    capability: &ProtocolCapabilities,
    routing: &xone_config::Routing,
    unavailable: Option<&str>,
    exact_out: bool,
) -> Value {
    let multi_hop = routing.max_hops >= 2 && routing.max_expansions >= 2;
    // Reverse search shares each hop's pool slots between terminal paths
    // and continuations. One slot on a two-token market cannot branch,
    // even across multiple hops. A single grid part still allows off-grid splits.
    let ordered_split = routing.max_splits >= 2
        && routing.max_candidates >= 2
        && routing.max_expansions >= 2
        && routing.max_pools_per_hop.is_none_or(|limit| limit >= 2);
    let reason = unavailable.or_else(|| {
        if !exact_out {
            Some("NO_EXACT_OUT_DIRECTION")
        } else if capability.exact_out_combinations.is_empty() {
            Some("UNSUPPORTED_CHAIN_OR_PROTOCOL")
        } else if !funded_combination_pool(pool) {
            Some(missing_funded_state(pool).unwrap_or("DEPLOYMENT_OR_STATE_MISMATCH"))
        } else if !multi_hop && !ordered_split {
            Some("ROUTING_LIMITS")
        } else {
            None
        }
    });
    json!({
        "scope": "POOL_ONLY",
        "multiHop": reason.is_none() && multi_hop,
        "orderedSplit": reason.is_none() && ordered_split,
        "reason": reason,
    })
}
