use super::*;
use axum::{extract::rejection::QueryRejection, http::header::CACHE_CONTROL, response::Response};
use xone_domain::SnapshotRef;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PoolQuery {
    chain_key: Option<String>,
    view_id: Option<String>,
    protocol_view_id: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PoolState<'a> {
    chain_key: &'a str,
    pool_id: &'a str,
    snapshot_ref: &'a SnapshotRef,
    view_id: &'a str,
    protocol_view_id: &'a str,
    graph_version: u64,
    state_hash: String,
    available: bool,
    unavailable_reason: Option<&'a str>,
    pool: &'a Pool,
}

pub(super) async fn get_pool(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
    query: std::result::Result<Query<PoolQuery>, QueryRejection>,
) -> std::result::Result<Response, HttpError> {
    let admission = api.admit(&headers, crate::Bucket::Quote)?;
    let Query(query) = query.map_err(|_| failure(err("INVALID_POOL_QUERY")))?;
    if id.trim().is_empty()
        || [&query.chain_key, &query.view_id, &query.protocol_view_id]
            .into_iter()
            .any(|value| value.as_ref().is_some_and(|s| s.trim().is_empty()))
    {
        return Err(failure(err("INVALID_POOL_QUERY")));
    }
    if query
        .chain_key
        .as_deref()
        .is_some_and(|chain| !admission.allows_chain(chain))
    {
        return Err(failure(err("TENANT_POLICY_DENIED")));
    }
    let lookup = || {
        api.replica
            .pool_view_if(query.chain_key.as_deref(), &id, |v| {
                admission.allows_chain(&v.reference.block.chain_key)
                    && admission.allows_source(&v.source)
            })
    };
    let (view, index) = lookup().map_err(failure)?;
    api.check_view(&view).map_err(failure)?;
    let pool = view
        .pools
        .get(index)
        .filter(|p| p.pool_id == id && p.chain_key == view.reference.block.chain_key)
        .ok_or_else(|| failure(err("QUOTE_STATE_CHANGED")))?;
    let protocol = view
        .protocol_views
        .get(&format!("{}@{}", pool.protocol, pool.adapter_version))
        .ok_or_else(|| failure(err("PROTOCOL_VIEW_MISSING")))?;
    if !protocol.is_valid()
        || query.view_id.as_ref().is_some_and(|v| *v != view.view_id)
        || query
            .protocol_view_id
            .as_ref()
            .is_some_and(|v| *v != protocol.view_id)
    {
        return Err(failure(err("QUOTE_STATE_CHANGED")));
    }
    let available = view.graph.has_pool_edges(&id);
    let state = PoolState {
        chain_key: &pool.chain_key,
        pool_id: &id,
        snapshot_ref: &view.reference,
        view_id: &view.view_id,
        protocol_view_id: &protocol.view_id,
        graph_version: view.graph_version,
        state_hash: hash(pool).map_err(failure)?,
        available,
        unavailable_reason: protocol.excluded_pools.get(&id).map(String::as_str),
        pool,
    };
    // A tick or bin ledger may take time to serialize. Recheck freshness,
    // publication and cross-chain uniqueness before releasing the body.
    let response = ([(CACHE_CONTROL, "private, no-store")], Json(state)).into_response();
    api.check_view(&view).map_err(failure)?;
    let (current, _) = lookup().map_err(failure)?;
    if !Arc::ptr_eq(&view, &current) {
        return Err(failure(err("QUOTE_STATE_CHANGED")));
    }
    Ok(response)
}
