//! Versioned capabilities describe admitted kernels, not live RPC/account readiness.
use serde::{Deserialize, Serialize};
use xone_domain::{Pool, Result};
pub const VERSION: &str = "xone-protocol-capabilities/42";
pub const PANCAKE_V2_SCOPE: &str = "WALLET_FREE_SIMPLE_PATH_OR_BSC_SINGLE_FACTORY_COMPLETE_SWAP_PATH";
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProtocolCapabilities {
    pub schema_version: u32,
    pub model_version: String,
    pub protocol: String,
    pub adapter_version: String,
    pub family: String,
    pub quote_modes: Vec<String>,
    pub token_behavior: String,
    pub requires_funds_context: bool,
    pub exact_out_route_scope: Option<String>,
    pub execution_preparation: bool,
    pub execution_route_scope: Option<String>,
    pub unsigned_transaction: bool,
    pub rpc_simulation: bool,
    pub account_creation: bool,
    pub native_funding: bool,
    pub native_sol_trading: bool,
    pub independent_simulation: bool,
    pub wallet_submission: bool,
    pub independent_production_verification: bool,
    pub production_ready: bool,
    pub execution_blocker: Option<String>,
}
pub fn describe(pool: &Pool) -> Result<ProtocolCapabilities> {
    pool.validate()?;
    Ok(describe_model(
        &pool.protocol,
        &pool.adapter_version,
        &pool.token_behavior,
    ))
}
pub fn catalog() -> std::collections::BTreeMap<String, ProtocolCapabilities> {
    xone_domain::protocols::NAMES
        .iter()
        .map(|name| {
            let adapter =
                xone_domain::protocols::protocol(name).map_or("unregistered", |p| p.adapter);
            ((*name).into(), describe_model(name, adapter, "standard"))
        })
        .collect()
}
fn describe_model(protocol: &str, adapter: &str, token_behavior: &str) -> ProtocolCapabilities {
    let profile = xone_domain::protocols::protocol(protocol);
    let exact_out = crate::exact_out::supports_protocol(protocol);
    let quote_supported = profile
        .is_some_and(|p| p.family != "rayclmm" || crate::raydium_clmm::supports_profile(protocol));
    let mut quote_modes = if quote_supported {
        vec!["EXACT_IN".into()]
    } else {
        Vec::new()
    };
    if exact_out {
        quote_modes.push("EXACT_OUT".into());
    }
    let meteora = xone_domain::meteora::supports_profile(protocol);
    let prepared = xone_domain::orca::supports_swap_profile(protocol)
        || xone_domain::raydium_clmm::supports_classic_profile(protocol)
        || meteora
        || protocol == xone_domain::raydium::PROFILE
        || xone_domain::pump_amm::supports_profile(protocol)
        || protocol == xone_domain::pump::PROFILE;
    let contextual = profile.is_some_and(|p| {
        matches!(
            p.family,
            "pancake-lm" | "pancake-bsc4" | "slipstream-context"
        )
    }) || crate::managed_v2_pool::supports_bpt_exact_out(protocol)
        || xone_domain::pump::supports_curve_profile(protocol)
        || xone_domain::pump_amm::supports_profile(protocol);
    ProtocolCapabilities {
        schema_version: 1,
        model_version: VERSION.into(),
        protocol: protocol.into(),
        adapter_version: adapter.into(),
        family: profile.map_or("unknown", |p| p.family).into(),
        quote_modes,
        token_behavior: token_behavior.into(),
        requires_funds_context: contextual,
        exact_out_route_scope: exact_out.then(|| {
            if protocol == xone_domain::raydium::LEGACY_PROFILE {
                "SINGLE_POOL_OR_MIXED_CLASSIC_SOLANA_ESTIMATE"
            } else if protocol == "aerodrome-slipstream" {
                "WALLET_FREE_SINGLE_POOL_OR_BASE_MIXED_SIMPLE_PATH"
            } else if protocol == "pancake-v1" {
                "WALLET_FREE_SIMPLE_PATH"
            } else if protocol == "pancake-v2" {
                PANCAKE_V2_SCOPE
            } else if protocol == xone_domain::v2_swap::PROFILE
                || crate::aerodrome::is_stable_profile(protocol)
                || crate::v3::supports_exact_out(protocol)
            {
                "SIMPLE_PATH_SINGLE_FACTORY"
            } else if crate::managed_v2_pool::supports_bpt_exact_out(protocol)
                || protocol == xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
            {
                "SINGLE_POOL_BPT_AND_UNDERLYING_ORDERED_ALLOCATION"
            } else if protocol == "balancer-v2-composable-regular"
                || crate::managed_v2_pool::supports_regular_exact_out(protocol)
            {
                "SINGLE_POOL_UNDERLYING_ORDERED_ALLOCATION"
            } else {
                "SINGLE_POOL_ORDERED_ALLOCATION"
            }
            .into()
        }),
        execution_preparation: prepared,
        execution_route_scope: prepared.then(|| "SINGLE_POOL_SINGLE_ROUTE".into()),
        unsigned_transaction: prepared,
        rpc_simulation: prepared,
        account_creation: prepared,
        native_funding: xone_domain::orca::supports_classic_profile(protocol)
            || xone_domain::raydium_clmm::supports_classic_profile(protocol)
            || meteora
            || protocol == xone_domain::raydium::PROFILE
            || xone_domain::pump_amm::supports_profile(protocol),
        native_sol_trading: protocol == xone_domain::pump::PROFILE,
        independent_simulation: prepared,
        wallet_submission: prepared
            && !matches!(
                protocol,
                xone_domain::orca_token_2022::PROFILE
                    | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
                    | xone_domain::raydium_clmm::ADVANCED_PROFILE
            ),
        independent_production_verification: false,
        production_ready: false,
        execution_blocker: if profile.is_none() {
            Some("PROTOCOL_UNSUPPORTED".into())
        } else {
            (!prepared).then(|| "EXECUTION_PREPARATION_ADAPTER_NOT_IMPLEMENTED".into())
        },
    }
}
