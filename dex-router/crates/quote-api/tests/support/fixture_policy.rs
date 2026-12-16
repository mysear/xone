//! In-memory fixture overrides are applied after loading the base file.
//! Rebind the effective router policy before constructing its first view.
use xone_config::ConfigSnapshot;

pub fn bind(mut snapshot: ConfigSnapshot) -> ConfigSnapshot {
    let config = &snapshot.config;
    snapshot.economic_hash = xone_domain::hash(&serde_json::json!({
        "api": {"quote_timeout_ms": config.api.quote_timeout_ms},
        "routing": config.routing,
        "simulation": config.simulation,
        "chains": config.chains,
    }))
    .unwrap();
    snapshot
}
