use serde_json::{json, Map, Value};
use xone_domain::TokenCapability;
use xone_state_replica::QuoteView;

/// Report only restrictions on the declared behavior. Keep the original
/// exclusion reason, which can be stronger for a shared physical resource.
pub(super) fn publish(view: &QuoteView, quality: &mut Value) {
    if view.graph.excluded_pools.is_empty() {
        return;
    }
    let mut restrictions = Map::new();
    for pool in view.pools.iter() {
        let capability = pool.token_capability();
        let reason = match capability {
            TokenCapability::Allowed => continue,
            TokenCapability::SimulationOnly => "EXECUTION_CONTEXT_AND_BALANCE_DELTAS_REQUIRED",
            TokenCapability::Blocked => "TOKEN_BEHAVIOR_BLOCKED",
            TokenCapability::Unknown => "TOKEN_BEHAVIOR_UNKNOWN",
        };
        restrictions.insert(
            pool.pool_id.clone(),
            json!({"capability": capability, "reason": reason}),
        );
    }
    if !restrictions.is_empty() {
        quality["tokenBehaviorRestrictions"] = Value::Object(restrictions);
    }
}
