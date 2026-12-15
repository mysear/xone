//! Local Geth and SBF quote-only mode. Both engines share one Router instance.
use axum::{extract::Request, http::StatusCode, middleware::Next, response::Response};
use serde_json::Value;
use std::path::Path;
use xone_config::{Chain, ConfigSnapshot, EvmSimulationProfile};
use xone_domain::Snapshot;

const SOLANA: &str = "solana:mainnet-beta";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Ready {
    snapshot: Snapshot,
    request: Value,
    rpc_url: String,
    owner_url: String,
    genesis_hash: String,
}

pub(super) struct Bank {
    pub(super) snapshot: Snapshot,
    pub(super) request: Value,
    chain: Chain,
    owner_url: String,
}

fn require_local(url: &str) {
    let port = url.strip_prefix("http://127.0.0.1:").unwrap();
    assert!(port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0));
}

impl Bank {
    pub(super) fn read(directory: &Path, config: &ConfigSnapshot) -> Self {
        let ready: Ready =
            serde_json::from_slice(&std::fs::read(directory.join("ready.json")).unwrap()).unwrap();
        require_local(&ready.rpc_url);
        require_local(&ready.owner_url);
        assert_eq!(ready.snapshot.reference.block.chain_key, SOLANA);
        assert_eq!(ready.request["chainKey"], SOLANA);
        assert_eq!(ready.request["verification"], "VERIFIED");
        let mut chain = config
            .config
            .chains
            .iter()
            .find(|c| c.key == "solana:localnet")
            .unwrap()
            .clone();
        chain.key = SOLANA.into();
        chain.genesis_hash = ready.genesis_hash;
        chain.rpc_urls = vec![ready.rpc_url];
        Self {
            snapshot: ready.snapshot,
            request: ready.request,
            chain,
            owner_url: ready.owner_url,
        }
    }

    pub(super) fn configure(&self, config: &mut ConfigSnapshot) {
        let cfg = &mut config.config;
        assert!(!cfg.api.transaction_submission_enabled);
        assert!(cfg.api.quote_concurrency >= 2);
        let [evm] = cfg.chains.as_slice() else {
            panic!("expected one EVM fixture");
        };
        assert_eq!(evm.rpc_urls.len(), 1);
        require_local(&evm.rpc_urls[0]);
        let sim = &mut cfg.simulation;
        sim.concurrency = match std::env::var("XONE_JOINT_EVM_CONCURRENCY").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("1") => 1,
            Ok("2") => 2,
            _ => panic!("XONE_JOINT_EVM_CONCURRENCY must be 1 or 2"),
        };
        if let Some(pin) = std::env::var_os("XONE_JOINT_EVM_WORKER_SHA256") {
            sim.evm_worker_sha256 = Some(pin.into_string().expect("UTF-8 worker SHA-256"));
        }
        assert_eq!(sim.evm_cancun_verified_chain, evm.key);
        assert!(sim.evm_cancun_verified_rpc_state && sim.evm_profiles.is_empty());
        // Move the single-bank harness settings into the production per-chain profile.
        let profile = EvmSimulationProfile {
            state_file: std::mem::take(&mut sim.state_file),
            allowed_targets: std::mem::take(&mut sim.allowed_targets),
            native_valuation: sim.native_valuation.take(),
            pancake_prepared_rpc: false,
            cancun_verified: true,
            cancun_rpc_state: std::mem::take(&mut sim.evm_cancun_verified_rpc_state),
            prague_verified: false,
            prague_rpc_state: false,
            osaka_verified: false,
            osaka_rpc_state: false,
        };
        sim.evm_profiles
            .insert(std::mem::take(&mut sim.evm_cancun_verified_chain), profile);
        cfg.chains.push(self.chain.clone());
        cfg.journal.source_urls = vec![self.owner_url.clone()];
        cfg.api.solana_runtime_manifest = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/sbf-runtime/rpc-capture.json"
        )
        .into();
        sim.solana_candidate_cost_max_plans = 4;
        sim.solana_compute_unit_price_micro_lamports = 1;
    }
}

pub(super) async fn quotes_only(request: Request, next: Next) -> Result<Response, StatusCode> {
    let path = request.uri().path();
    let evidence = path
        .strip_prefix("/internal/quotes/")
        .and_then(|rest| rest.strip_suffix("/evidence"))
        .is_some_and(|id| !id.is_empty() && !id.contains('/'));
    match (request.method().as_str(), path) {
        ("GET", "/metrics") | ("POST", "/v1/quote" | "/v1/quote-exact-out" | "/v1/quotes") => {}
        ("GET", _) if evidence => {}
        _ => return Err(StatusCode::METHOD_NOT_ALLOWED),
    }
    Ok(next.run(request).await)
}
