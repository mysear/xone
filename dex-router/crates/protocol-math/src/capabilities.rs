//! Versioned capabilities describe admitted kernels, not live RPC/account readiness.
use crate::aerodrome::{VELODROME_VOLATILE_PROFILE, VOLATILE_PROFILE};
use serde::{Deserialize, Serialize};
use xone_domain::{
    lfj::PROFILE as LFJ, pancake_bsc_lm::PROFILE as BSC_LM,
    slipstream_context::PROFILE as SLIPSTREAM,
};
use xone_domain::{Pool, Result};
pub const VERSION: &str = "xone-protocol-capabilities/46";
const EXACT_TARGET_SURPLUS_POLICY: &str = "EXACT_TARGET";
const MINIMUM_TARGET_SURPLUS_POLICY: &str = "MINIMUM_TARGET_WITH_SURPLUS";
pub const PANCAKE_V2_SCOPE: &str =
    "WALLET_FREE_SIMPLE_PATH_OR_BSC_SINGLE_FACTORY_COMPLETE_SWAP_PATH";

/// Static upper bounds for addressed FAST quotes. Each leg must meet its own
/// protocol's state, fee, funding and surplus policy on the same snapshot.
/// The deployed pools, request budget and returned plan determine actual use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExactOutCombination {
    pub chain_key: String,
    pub protocols: Vec<String>,
    pub verification: String,
    pub quote_only: bool,
    pub max_hops: u8,
    pub ordered_splits: bool,
    pub requires_caller: bool,
    pub requires_recipient: bool,
    pub requires_standard_tokens: bool,
    pub requires_deployment_match: bool,
    pub required_state: String,
    pub fee_policy: String,
    pub surplus_policy: String,
    pub funding: String,
}

const COMBINATIONS: &[(&str, &[&str])] = &[
    ("evm:10", &[VELODROME_VOLATILE_PROFILE, "uniswap-v3"]),
    ("evm:56", &["pancake-v2", "pancake-v3", BSC_LM]),
    ("evm:8453", &[VOLATILE_PROFILE, "uniswap-v3", SLIPSTREAM]),
    ("evm:43114", &[LFJ, "uniswap-v3"]),
];

/// Supported protocol set for these funded combinations, including the
/// originating protocol. Other route families have separate admission rules.
pub fn exact_out_combination_protocols(chain: &str) -> &'static [&'static str] {
    COMBINATIONS
        .iter()
        .find_map(|&(key, profiles)| (key == chain).then_some(profiles))
        .unwrap_or_default()
}

fn combinations(protocol: &str, chain: Option<&str>) -> Vec<ExactOutCombination> {
    let (state, fee, funding) = match protocol {
        VOLATILE_PROFILE | VELODROME_VOLATILE_PROFILE => {
            ("OBSERVED_RAW_BALANCES", "POOL_FEE", "EXTERNAL_PAIR_FUNDING")
        }
        "pancake-v2" => (
            "COMPLETE_V2_SWAP_STATE",
            "PAIR_FEE",
            "EXTERNAL_PAIR_FUNDING",
        ),
        "uniswap-v3" | "pancake-v3" => (
            "DEPLOYED_V3_TICKS",
            "POOL_FEE_TIER",
            "EXTERNAL_CALLBACK_FUNDING",
        ),
        BSC_LM => (
            "V3_LM_REWARD_LEDGER",
            "POOL_FEE_TIER",
            "EXTERNAL_CALLBACK_FUNDING",
        ),
        SLIPSTREAM => (
            "SLIPSTREAM_FEE_CONTEXT",
            "ORIGIN_BOUND",
            "EXTERNAL_CALLBACK_FUNDING",
        ),
        LFJ => (
            "LFJ_BINS_AND_ORACLE",
            "DYNAMIC_BIN_FEE",
            "EXTERNAL_PAIR_FUNDING",
        ),
        _ => return Vec::new(),
    };
    COMBINATIONS
        .iter()
        .filter(|(key, profiles)| chain.is_none_or(|c| c == *key) && profiles.contains(&protocol))
        .map(|&(key, profiles)| ExactOutCombination {
            chain_key: key.into(),
            protocols: profiles.iter().map(|&name| name.into()).collect(),
            verification: "FAST".into(),
            quote_only: true,
            max_hops: 8,
            ordered_splits: true,
            requires_caller: true,
            requires_recipient: true,
            requires_standard_tokens: true,
            requires_deployment_match: true,
            required_state: state.into(),
            fee_policy: fee.into(),
            surplus_policy: if protocol == LFJ {
                "EXPLICIT_INTERMEDIATE_AND_OUTPUT_SURPLUS"
            } else {
                "EXACT_TARGET"
            }
            .into(),
            funding: funding.into(),
        })
        .collect()
}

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
    /// Output policy for ExactOut. Older capability documents may omit this
    /// field and are interpreted as exact-target routes.
    #[serde(default = "default_surplus_policy")]
    pub surplus_policy: String,
    pub requires_funds_context: bool,
    /// Baseline scope retained for clients predating addressed combinations.
    pub exact_out_route_scope: Option<String>,
    #[serde(default)]
    pub exact_out_combinations: Vec<ExactOutCombination>,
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

fn default_surplus_policy() -> String {
    EXACT_TARGET_SURPLUS_POLICY.into()
}

fn surplus_policy(protocol: &str) -> &'static str {
    if xone_domain::protocols::exact_out_surplus_profile(protocol) {
        MINIMUM_TARGET_SURPLUS_POLICY
    } else {
        EXACT_TARGET_SURPLUS_POLICY
    }
}

pub fn describe(pool: &Pool) -> Result<ProtocolCapabilities> {
    pool.validate()?;
    Ok(describe_model(
        &pool.protocol,
        &pool.adapter_version,
        &pool.token_behavior,
        Some(&pool.chain_key),
    ))
}
pub fn catalog() -> std::collections::BTreeMap<String, ProtocolCapabilities> {
    xone_domain::protocols::NAMES
        .iter()
        .map(|name| {
            let adapter =
                xone_domain::protocols::protocol(name).map_or("unregistered", |p| p.adapter);
            (
                (*name).into(),
                describe_model(name, adapter, "standard", None),
            )
        })
        .collect()
}
fn describe_model(
    protocol: &str,
    adapter: &str,
    token_behavior: &str,
    chain: Option<&str>,
) -> ProtocolCapabilities {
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
        surplus_policy: surplus_policy(protocol).into(),
        requires_funds_context: contextual,
        exact_out_combinations: if exact_out && profile.is_some_and(|p| p.adapter == adapter) {
            combinations(protocol, chain)
        } else {
            Vec::new()
        },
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
