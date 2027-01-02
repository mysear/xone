//! Amount-specific exact-output paths for the fixed original Router02 template.
use crate::{Budget, Edge, Funds, Graph, ProbeScope, ReplayPools, SearchExecution};
use crate::{
    capacity_limited, capacity_probe_error, refine_capacity, uses_singleton_signed_execution,
    validate_singleton_execution_amount, CapacityProbe,
    SINGLETON_EXECUTION_AMOUNT_RANGE,
};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::OnceLock,
    time::Instant,
};
use xone_domain::{err, pancake_bsc_lm::PROFILE as BSC_LM, Amount, Pool, Result};
use xone_domain::slipstream_context::PROFILE as SLIPSTREAM;
use xone_domain::lfj::PROFILE as LFJ;

pub const SEARCH_STRATEGY: &str = "REVERSE_TOKEN_BEAM_V72";
pub const MAX_SHARED_CURVE_REPRICINGS: usize = 4;
pub const SHARED_CURVE_REPRICING_LIMIT: &str = "EXACT_OUT_SHARED_CURVE_REPRICING_LIMIT";

#[cfg(test)]
mod probe_oracle;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactOutPathQuote {
    pub edges: Vec<Edge>,
    pub tokens: Vec<String>,
    pub amounts: Vec<Amount>,
    /// Units for mixed asset/share traces. Empty means all token atomic units.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub amount_units: Vec<String>,
    pub amount_in: Amount,
    pub amount_out: Amount,
    /// Minimum target when physical Pair delivery includes explicit surplus.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_output: Option<Amount>,
    /// Target proposed for this leg by the retained split-capacity search.
    /// The optimizer replays the entire allocation.
    #[serde(skip)]
    pub split_seed_output: Option<Amount>,
    /// Output delivered by an intermediate Pair beyond the next hop's input.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub intermediate_surplus: BTreeMap<String, Amount>,
    /// Native vault-to-vault transfer fees keyed by the sending hop index.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub intermediate_transfer_fees: BTreeMap<usize, Amount>,
    pub factory: String,
}
impl ExactOutPathQuote {
    pub fn output_target(&self) -> &Amount {
        self.target_output.as_ref().unwrap_or(&self.amount_out)
    }

    pub fn validate_intermediate_transfer_fees(&self) -> Result<()> {
        for (&hop, fee) in &self.intermediate_transfer_fees {
            if !self.edges.get(hop).is_some_and(|edge| edge.orca_two_hop)
                || hop == self.edges.len() - 1
                || fee.0.is_zero()
                || self.amounts.get(hop + 1).is_none_or(|gross| fee >= gross)
                || self.tokens.get(hop + 1).is_none_or(|token| self.intermediate_surplus.contains_key(token))
                || self.amount_units.get(hop + 1).is_some_and(|unit| unit != "token-atom")
            {
                return Err(err("EXACT_OUT_INVALID_INTERMEDIATE_TRANSFER_FEE"));
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug)]
pub struct ExactOutSearchResult {
    pub supplement: crate::SupplementStats,
    /// Every full-order probe of a complete path lacked tick evidence.
    pub insufficient_tick_data: bool,
    /// Best retained fundable full order when every full-order fee was available.
    pub priced_seed: Option<usize>,
    pub fee_probe_path_limit_hit: bool,
    pub fee_probe_deadline_hit: bool,
    /// Only populated when the same missing evidence blocks every possible
    /// final edge, all of which must be direct pairs of the requested tokens.
    pub missing_direct_state: Option<&'static str>,
    pub candidate_limit_dropped: usize,
    pub search_work_limit_hit: bool,
    pub pool_limit_hit: bool,
    pub traversal_limit_hit: bool,
    pub traversal: Option<xone_protocol_math::work_budget::TraversalUsage>,
    pub candidates: crate::Candidates<ExactOutPathQuote>,
    pub excluded_pools: BTreeMap<String, String>,
    pub budget_exhausted: bool,
    pub refinement_deadline_hit: bool,
    pub expansions: usize,
    pub evaluations: usize,
    pub max_labels_per_token: usize,
    pub dropped_labels: usize,
}

pub fn compare_input_rates(a: &ExactOutPathQuote, b: &ExactOutPathQuote) -> std::cmp::Ordering {
    (&a.amount_in.0 * &b.output_target().0)
        .cmp(&(&b.amount_in.0 * &a.output_target().0))
        .then_with(|| b.output_target().cmp(a.output_target()))
        .then_with(|| b.amount_out.cmp(&a.amount_out))
        .then_with(|| a.edges.len().cmp(&b.edges.len()))
}

/// Whether a protocol can participate in the cross-family estimate search.
/// The complete path still undergoes continuity and shared-state validation.
pub fn mixed_estimate_protocol(chain: &str, protocol: &str) -> bool {
    use xone_protocol_math::aerodrome::{
        STABLE_PROFILE, VELODROME_STABLE_PROFILE, VELODROME_VOLATILE_PROFILE, VOLATILE_PROFILE,
    };
    if chain.starts_with("solana:") {
        return crate::solana_mixed_estimate_protocol(protocol);
    }
    matches!(
        (chain, protocol),
        (
            "evm:1" | "evm:137",
            "uniswap-v2" | xone_domain::v2_swap::PROFILE | "uniswap-v3"
        )
            | ("evm:137", xone_domain::trident::PROFILE)
            | (
                "evm:56",
                "pancake-v1" | "pancake-v2" | "pancake-v3"
                    | xone_domain::pancake_bsc_lm::PROFILE
                    | xone_domain::pancake_lm::PROFILE
            )
            | ("evm:42161", "sushiswap-v2" | "uniswap-v3")
            | (
                "evm:8453",
                VOLATILE_PROFILE | STABLE_PROFILE | "uniswap-v3" | "aerodrome-slipstream"
                    | xone_domain::slipstream_context::PROFILE
            )
            | (
                "evm:10",
                VELODROME_VOLATILE_PROFILE | VELODROME_STABLE_PROFILE | "uniswap-v3"
            )
            | ("evm:43114", xone_domain::lfj::PROFILE | "uniswap-v3")
    ) || mixed_estimate_singleton(chain, protocol)
        || (chain == "evm:1"
        && (xone_domain::protocols::curve_exact_out_quote(protocol) || balancer_static_estimate(protocol)))
}

/// Ordered mixed V2/V3 executor paths use native exact-output math at each hop.
pub fn mixed_v2_v3_path(edges: &[Edge]) -> bool {
    let mut v2 = false;
    let mut v3 = false;
    for edge in edges {
        match edge.protocol.as_str() {
            xone_domain::v2_swap::PROFILE => v2 = true,
            "uniswap-v3" => v3 = true,
            _ => return false,
        }
    }
    v2 && v3
}

/// These quotes have separately pinned factories. They do not use the
/// Uniswap V2-complete mixed executor or share its execution capability.
pub fn funded_mixed_pair_v3_path(chain: &str, edges: &[Edge]) -> bool {
    if !(2..=8).contains(&edges.len()) {
        return false;
    }
    let mut pairs = 0;
    for edge in edges {
        if single_pair_profile(chain, &edge.protocol) {
            pairs += 1;
        } else if !deployed_v3_profile(chain, &edge.protocol) {
            return false;
        }
    }
    pairs > 0 && pairs < edges.len()
}

// Match the Go parser's provider_catalog_template.go V3 deployments.
fn mixed_v3_deployment(chain: &str) -> Option<(&'static str, &'static str)> {
    match chain {
        "evm:43114" => Some((
            "0x740b1c1de25031c31ff4fc9a62f554a55cdc1bad",
            "8e2e7189ed878d23159e2f650684b91220a4a69e433c59cf298653302b813b1b",
        )),
        "evm:56" => Some((
            xone_domain::v3::PANCAKE_V3_BSC_FACTORY,
            xone_domain::v3::PANCAKE_V3_BSC_FACTORY_SHA256,
        )),
        "evm:8453" => Some((
            "0x33128a8fc17869897dce68ed026d694621f6fdfd",
            "8545609892cc8d7d608dd4420ee110ab98448730570824fb029228e33846d28c",
        )),
        "evm:10" => Some((
            "0x1f98431c8ad98523631ae4a59f267346ea31f984",
            "fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572",
        )),
        _ => None,
    }
}

pub fn mixed_pair_v3_factories(chain: &str) -> Option<(&'static str, &'static str)> {
    let pair = if chain == "evm:56" {
        xone_domain::v2_swap::PANCAKE_FACTORY
    } else if chain == "evm:43114" {
        AVALANCHE_LFJ_FACTORY
    } else {
        volatile_deployment(chain)?.0
    };
    Some((pair, mixed_v3_deployment(chain)?.0))
}

// The Avalanche parser admits both generations of LFJ v2.1 implementation.
const AVALANCHE_LFJ_FACTORY: &str = "0x8e42f2f4101563bf679975178e880fd87d3efd4e";
const LFJ_IMPLEMENTATIONS: [(&str, &str); 2] = [
    ("0xee5a90098b270596ec35d637b30d908c862c86df",
     "4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c"),
    ("0x3e30fdae04c08fc20fa2fe0cf55c95d99a9c2d8f",
     "1a2aedfcc079df9cf6a43e9754a0d51725b0e22503e4350c9251643df292aa68"),
];

pub fn avalanche_lfj_deployment_address(address: &str) -> bool {
    address == AVALANCHE_LFJ_FACTORY
        || LFJ_IMPLEMENTATIONS.iter().any(|(implementation, _)| *implementation == address)
        || mixed_v3_deployment("evm:43114").is_some_and(|(factory, _)| address == factory)
}

pub fn avalanche_lfj_path(edges: &[Edge]) -> bool {
    (1..=8).contains(&edges.len())
        && edges.iter().all(|edge| matches!(edge.protocol.as_str(), LFJ | "uniswap-v3"))
}

/// Retain the standalone policy for repeated visits to one LFJ pair.
pub fn uses_avalanche_lfj_paths<'a>(paths: impl Iterator<Item = &'a [Edge]>) -> bool {
    let mut pair = None;
    let mut uni = false;
    for edges in paths {
        for edge in edges {
            match edge.protocol.as_str() {
                LFJ if edges.len() > 1 => return true,
                LFJ => {
                    if *pair.get_or_insert(&edge.pool_id) != &edge.pool_id {
                        return true;
                    }
                }
                "uniswap-v3" => uni = true,
                _ => {}
            }
        }
    }
    pair.is_some() && uni
}

fn combination_pool<'a>(pools: &'a BTreeMap<String, Pool>, edge: &Edge) -> Result<&'a Pool> {
    let pool = pools.get(&edge.pool_id).ok_or_else(|| err("MISSING_POOL"))?;
    if pool.protocol != edge.protocol {
        return Err(err("EXACT_OUT_PATH_PROTOCOL"));
    }
    Ok(pool)
}

/// Check each physical pair once before any leg updates its bins or oracle.
pub fn validate_avalanche_lfj_combination<'a>(
    pools: &BTreeMap<String, Pool>,
    edges: impl Iterator<Item = &'a Edge>,
    funds: Funds<'_>,
) -> Result<()> {
    validate_avalanche_pools(edges.map(|e| combination_pool(pools, e)), Some(funds))
}

fn validate_avalanche_pools<'a>(
    pools: impl Iterator<Item = Result<&'a Pool>>,
    funds: Option<Funds<'_>>,
) -> Result<()> {
    let mut bank = None;
    let mut timestamp = None;
    let mut ids = BTreeSet::new();
    let mut tokens = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let mut token_codes = BTreeMap::new();
    for pool in pools {
        let pool = pool?;
        if pool.chain_key != "evm:43114" {
            return Err(err("EXACT_OUT_PATH_PROTOCOL"));
        }
        if !ids.insert(pool.pool_id.as_str()) {
            continue;
        }
        for address in [&pool.pool_id, &pool.token0, &pool.token1] {
            xone_domain::protocols::validate_address(address)?;
            if address == xone_domain::singleton::ZERO_ADDRESS
                || avalanche_lfj_deployment_address(address)
                || funds.is_some_and(|f| address.eq_ignore_ascii_case(f.sender)
                    || address.eq_ignore_ascii_case(f.recipient))
            {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
        }
        tokens.extend([pool.token0.as_str(), pool.token1.as_str()]);
        let tier = if pool.protocol == LFJ {
            let s = pool.lfj.as_ref().ok_or_else(|| err("LFJ_STATE_REQUIRED"))?;
            if s.factory != AVALANCHE_LFJ_FACTORY
                || s.factory_code_sha256 != "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6"
                || !LFJ_IMPLEMENTATIONS.contains(&(s.implementation.as_str(), s.implementation_code_sha256.as_str()))
                || s.code_sha256 != xone_domain::lfj::clone_sha256(
                    &s.implementation, &pool.token0, &pool.token1, s.bin_step,
                )?
            {
                return Err(err("EXACT_OUT_PATH_PROTOCOL"));
            }
            let snapshot = (s.block_number, &s.block_hash, s.timestamp);
            if *bank.get_or_insert(snapshot) != snapshot
                || *timestamp.get_or_insert(s.timestamp) != s.timestamp
            {
                return Err(err("LFJ_SNAPSHOT_BANK"));
            }
            for (token, code) in [(&pool.token0, &s.token0_code_sha256), (&pool.token1, &s.token1_code_sha256)] {
                if token_codes.insert(token, code).is_some_and(|old| old != code) {
                    return Err(err("LFJ_TOKEN_CODE_CONFLICT"));
                }
            }
            u64::from(s.bin_step)
        } else if pool.protocol == "uniswap-v3" && deployed_v3(pool) {
            if let Some(oracle) = pool.v3.as_ref().and_then(|v| v.oracle.as_ref()) {
                if *timestamp.get_or_insert(oracle.bank_unix_timestamp) != oracle.bank_unix_timestamp {
                    return Err(err("V3_ORACLE_SNAPSHOT_BANK"));
                }
            }
            pool.fee_numerator
        } else {
            return Err(err("EXACT_OUT_PATH_PROTOCOL"));
        };
        // Factory registration is symmetric; execution still follows X/Y order.
        let (a, b) = (&pool.token0, &pool.token1);
        if !keys.insert((&pool.protocol, a.min(b), a.max(b), tier)) {
            return Err(err("EXACT_OUT_INVALID_PAIR_SPLIT"));
        }
    }
    if !tokens.is_disjoint(&ids)
        || funds.is_some_and(|f| [f.sender, f.recipient].iter()
            .any(|a| avalanche_lfj_deployment_address(&a.to_ascii_lowercase())))
    {
        return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
    }
    Ok(())
}

fn mixed_estimate_singleton(chain: &str, protocol: &str) -> bool {
    matches!(
        (chain, protocol),
        ("evm:1", "uniswap-v4") | ("evm:56", "pancake-infinity-cl")
    )
}

fn balancer_static_estimate(protocol: &str) -> bool {
    matches!(
        protocol,
        "balancer-v2-weighted2-equal"
            | "balancer-v2-weighted2-static"
            | "balancer-v2-weighted-multi"
            | "balancer-v2-stable2"
    )
}

/// These funded quotes require observed pair balances on each hop.
pub fn single_pair_profile(chain: &str, protocol: &str) -> bool {
    use xone_protocol_math::aerodrome::{VELODROME_VOLATILE_PROFILE, VOLATILE_PROFILE};
    matches!((chain, protocol), ("evm:8453", VOLATILE_PROFILE) | ("evm:10", VELODROME_VOLATILE_PROFILE) | ("evm:56", "pancake-v2"))
}

/// OP Stack volatile pairs support funded linear hops.
/// This checks the path shape. Replay also binds every pool to its deployment.
pub fn funded_volatile_path(chain: &str, edges: &[Edge]) -> bool {
    (1..=8).contains(&edges.len())
        && volatile_deployment(chain).is_some()
        && edges.iter().all(|edge| single_pair_profile(chain, &edge.protocol))
}

/// Shape only. Each Pair must also have complete state at the same BSC block.
pub fn funded_pancake_path(chain: &str, edges: &[Edge]) -> bool {
    chain == "evm:56"
        && (1..=8).contains(&edges.len())
        && edges.iter().all(|edge| edge.protocol == "pancake-v2")
}

/// Factory and implementation bound by the Go parser's OP Stack V2 proofs.
pub fn volatile_deployment(chain: &str) -> Option<(&'static str, &'static str)> {
    match chain {
        "evm:8453" => Some((
            "0x420dd381b31aef6683db6b902084cb0ffece40da",
            "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7",
        )),
        "evm:10" => Some((
            "0xf1046053aa5682b4f9a81b5481394da16be5ff5a",
            "0x95885af5492195f0754be71ad1545fe81364e531",
        )),
        _ => None,
    }
}

fn volatile_family(pool: &Pool) -> Result<crate::SplitFamily<'_>> {
    let state = pool.stable.as_ref().ok_or_else(|| err("STABLE_STATE_REQUIRED"))?;
    let (factory, implementation) = volatile_deployment(&pool.chain_key)
        .ok_or_else(|| err("EXACT_OUT_PROTOCOL_UNSUPPORTED"))?;
    if state.factory != factory
        || state.implementation != implementation
        || estimate_only_pool(pool)
        || pool.token0 >= pool.token1
    {
        return Err(err("EXACT_OUT_PATH_PROTOCOL"));
    }
    for address in [&pool.pool_id, &pool.token0, &pool.token1] {
        xone_domain::protocols::validate_address(address)?;
        if address == xone_domain::singleton::ZERO_ADDRESS
            || address == factory
            || address == implementation
        {
            return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
        }
    }
    Ok(crate::SplitFamily::Volatile {
        chain: &pool.chain_key,
        factory_code: &state.factory_code_sha256,
        implementation_code: &state.implementation_code_sha256,
    })
}

fn deployed_v3_profile(chain: &str, protocol: &str) -> bool {
    matches!((chain, protocol),
        ("evm:56", "pancake-v3" | BSC_LM) | ("evm:8453" | "evm:10", "uniswap-v3")
            | ("evm:8453", SLIPSTREAM))
}

pub fn deployed_v3_path(chain: &str, edges: &[Edge]) -> bool {
    (1..=8).contains(&edges.len())
        && edges.iter().all(|edge| deployed_v3_profile(chain, &edge.protocol))
}

const BSC_CHEF: &str = "0x556b9306565093c855aea9ae92a594704c2cd59e";
const BSC_CHEF_CODE: &str = "00995b24b10370a4827f027d75a5e670dd0fba0e2bf67da3d39f718bced9e217";

// Keep these identities aligned with the Go parser's slipstream_state_proof.go.
pub const BASE_SLIPSTREAM_FACTORY: &str = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a";
const BASE_SLIPSTREAM_IMPLEMENTATION: &str = "0xec8e5342b19977b4ef8892e02d8daecfa1315831";
const BASE_SLIPSTREAM_VOTER: &str = "0x16613524e02ad97edfef371bc883f2f5d6c480a5";

pub fn base_slipstream_deployment_address(address: &str) -> bool {
    matches!(address, BASE_SLIPSTREAM_FACTORY | BASE_SLIPSTREAM_IMPLEMENTATION | BASE_SLIPSTREAM_VOTER)
}

/// Repeated single-hop fills of one pool retain the original policy, even
/// when the order also has unrelated General legs.
pub fn uses_base_slipstream_paths<'a>(paths: impl Iterator<Item = &'a [Edge]>) -> bool {
    let (mut context, mut peer) = (None, false);
    for edges in paths {
        for edge in edges {
            match edge.protocol.as_str() {
                SLIPSTREAM => {
                    if edges.len() > 1 || *context.get_or_insert(&edge.pool_id) != &edge.pool_id {
                        return true;
                    }
                }
                xone_protocol_math::aerodrome::VOLATILE_PROFILE | "uniswap-v3" => peer = true,
                _ => {}
            }
        }
    }
    context.is_some() && peer
}

fn deployed_slipstream(pool: &Pool) -> bool {
    pool.chain_key == "evm:8453" && pool.token0 < pool.token1 && pool.token_behavior == "standard"
        && pool.slipstream_context.as_ref().is_some_and(|s| {
            s.core.factory == BASE_SLIPSTREAM_FACTORY
                && s.core.factory_code_sha256 == "29a4d3127bb351bd76ca8a358395d1fab8e78e412e2a6bd126b929fe848354b6"
                && s.core.implementation == BASE_SLIPSTREAM_IMPLEMENTATION
                && s.core.implementation_code_sha256 == "32b6a58cda63ff463603ed87921decc25b2be3345e39314005a5c818df3e984a"
                && s.core.code_sha256 == "7fa75bb1ddfc1d399be748d957471bb8246b0bc09e19dd057b666eecb1dd93c2"
                && s.factory_voter == BASE_SLIPSTREAM_VOTER
        })
}

/// Domain validation binds the pool key by tick spacing (not the dynamic
/// swap fee) and the shared module facts. Also bind disjoint routes to one
/// bank and prevent one route's token or pool from aliasing another's roles.
pub fn validate_base_slipstream_combination<'a>(
    pools: &BTreeMap<String, Pool>,
    edges: impl Iterator<Item = &'a Edge>,
    funds: Funds<'_>,
) -> Result<()> {
    validate_slipstream_pools(edges.map(|e| combination_pool(pools, e)), Some(funds))
}

fn validate_slipstream_pools<'a>(
    pools: impl Iterator<Item = Result<&'a Pool>>,
    funds: Option<Funds<'_>>,
) -> Result<()> {
    let chain = "evm:8453";
    let (pair, implementation) = volatile_deployment(chain).ok_or_else(|| err("EXACT_OUT_PATH_PROTOCOL"))?;
    let (uni, _) = mixed_v3_deployment(chain).ok_or_else(|| err("EXACT_OUT_PATH_PROTOCOL"))?;
    let mut internal = BTreeSet::from([pair, implementation, uni, BASE_SLIPSTREAM_FACTORY,
        BASE_SLIPSTREAM_IMPLEMENTATION, BASE_SLIPSTREAM_VOTER]);
    let mut ids = BTreeSet::new();
    let mut tokens = BTreeSet::new();
    let mut tiers = BTreeSet::new();
    let mut bank = None;
    let mut timestamp = None;
    for pool in pools {
        let pool = pool?;
        if pool.chain_key != chain {
            return Err(err("EXACT_OUT_PATH_PROTOCOL"));
        }
        if !ids.insert(pool.pool_id.as_str()) {
            continue;
        }
        for address in [&pool.pool_id, &pool.token0, &pool.token1] {
            xone_domain::protocols::validate_address(address)?;
            if address == xone_domain::singleton::ZERO_ADDRESS {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
        }
        tokens.extend([pool.token0.as_str(), pool.token1.as_str()]);
        if single_pair_profile(chain, &pool.protocol) {
            volatile_family(pool)?;
            continue;
        }
        if !deployed_v3_profile(chain, &pool.protocol) || !deployed_v3(pool) {
            return Err(err("EXACT_OUT_PATH_PROTOCOL"));
        }
        if let Some(s) = &pool.slipstream_context {
            internal.extend([s.swap_fee_module.address.as_str(), s.unstaked_fee_module.address.as_str(),
                s.factory_registry.as_str(), s.gauge.as_str(), s.voter_gauge.as_str(), s.nft.as_str()]);
            let snapshot = (s.block_number, &s.block_hash, s.timestamp);
            if *bank.get_or_insert(snapshot) != snapshot
                || *timestamp.get_or_insert(s.timestamp) != s.timestamp
            {
                return Err(err("SLIPSTREAM_SNAPSHOT_BANK"));
            }
        } else {
            if !tiers.insert((&pool.token0, &pool.token1, pool.fee_numerator)) {
                return Err(err("EXACT_OUT_INVALID_PAIR_SPLIT"));
            }
            if let Some(oracle) = pool.v3.as_ref().and_then(|v| v.oracle.as_ref()) {
                if *timestamp.get_or_insert(oracle.bank_unix_timestamp) != oracle.bank_unix_timestamp {
                    return Err(err("V3_ORACLE_SNAPSHOT_BANK"));
                }
            }
        }
    }
    if !tokens.is_disjoint(&internal) || !ids.is_disjoint(&internal) || !tokens.is_disjoint(&ids)
        || funds.is_some_and(|f| internal.iter().chain(&tokens).chain(&ids).any(|address| {
            address.eq_ignore_ascii_case(f.sender) || address.eq_ignore_ascii_case(f.recipient)
        }))
    {
        return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
    }
    Ok(())
}

/// Independent one-hop LM legs retain General compatibility unless the
/// order also uses a Pancake V2 or plain Pancake V3 deployment.
pub fn uses_bsc_lm_paths<'a>(paths: impl Iterator<Item = &'a [Edge]>) -> bool {
    let (mut lm, mut pancake) = (false, false);
    for edges in paths {
        for edge in edges {
            match edge.protocol.as_str() {
                BSC_LM if edges.len() > 1 => return true,
                BSC_LM => lm = true,
                "pancake-v2" | "pancake-v3" => pancake = true,
                _ => {}
            }
        }
    }
    lm && pancake
}

fn deployed_v3(pool: &Pool) -> bool {
    if pool.protocol == SLIPSTREAM {
        return deployed_slipstream(pool);
    }
    let core = if pool.protocol == BSC_LM {
        pool.pancake_bsc_lm.as_ref().map(|s| &s.ledger)
            .filter(|s| s.master_chef.address == BSC_CHEF && s.master_chef.code_sha256 == BSC_CHEF_CODE)
            .map(|s| &s.core)
    } else {
        pool.v3.as_ref()
    };
    pool.token_behavior == "standard" && pool.token0 < pool.token1
        && core.is_some_and(|v3| {
            mixed_v3_deployment(&pool.chain_key)
                == Some((v3.factory.as_str(), v3.factory_code_sha256.as_str()))
                && v3.implementation.is_empty()
        })
}

/// Bind the entire funded order before replay. MasterChef globals are shared,
/// but each pool's reward accumulator and migration chain are independent.
pub fn validate_bsc_lm_combination<'a>(
    pools: &BTreeMap<String, Pool>,
    edges: impl Iterator<Item = &'a Edge>,
    funds: Funds<'_>,
) -> Result<()> {
    validate_lm_pools(edges.map(|e| combination_pool(pools, e)), Some(funds))
}

fn validate_lm_pools<'a>(
    pools: impl Iterator<Item = Result<&'a Pool>>,
    funds: Option<Funds<'_>>,
) -> Result<()> {
    use xone_domain::{v2_swap::PANCAKE_FACTORY, v3::PANCAKE_V3_BSC_FACTORY};
    let mut bank = None;
    let mut timestamp = None;
    let mut chef = None;
    let mut tiers = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut internal = BTreeSet::from([PANCAKE_FACTORY, PANCAKE_V3_BSC_FACTORY, BSC_CHEF]);
    let mut tokens = BTreeSet::new();
    for pool in pools {
        let pool = pool?;
        if pool.chain_key != "evm:56" {
            return Err(err("EXACT_OUT_PATH_PROTOCOL"));
        }
        if !visited.insert(&pool.pool_id) {
            continue;
        }
        for address in [&pool.pool_id, &pool.token0, &pool.token1] {
            xone_domain::protocols::validate_address(address)?;
            if address == xone_domain::singleton::ZERO_ADDRESS {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
        }
        if !internal.insert(&pool.pool_id) {
            return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
        }
        tokens.extend([pool.token0.as_str(), pool.token1.as_str()]);
        let snapshot = if pool.protocol == "pancake-v2" {
            let swap = pool.v2.as_ref().and_then(|pair| pair.swap.as_ref())
                .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
            (swap.bank_block_number, &swap.bank_block_hash, swap.bank_unix_timestamp)
        } else {
            if !deployed_v3_profile("evm:56", &pool.protocol) || !deployed_v3(pool) {
                return Err(err("EXACT_OUT_PATH_PROTOCOL"));
            }
            if !tiers.insert((&pool.token0, &pool.token1, pool.fee_numerator)) {
                return Err(err("EXACT_OUT_INVALID_PAIR_SPLIT"));
            }
            let Some(state) = &pool.pancake_bsc_lm else {
                if let Some(oracle) = pool.v3.as_ref().and_then(|v| v.oracle.as_ref()) {
                    if *timestamp.get_or_insert(oracle.bank_unix_timestamp) != oracle.bank_unix_timestamp {
                        return Err(err("V3_ORACLE_SNAPSHOT_BANK"));
                    }
                }
                continue;
            };
            let ledger = &state.ledger;
            // validate_pool_dependencies already binds shared period inputs
            // and PIDs. Only the additional cross-hop aliases remain here.
            chef = Some(&ledger.master_chef);
            if !internal.insert(&ledger.lm.address)
                || state.predecessors.iter().any(|p| !internal.insert(&p.address))
            {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
            (ledger.block_number, &ledger.block_hash, ledger.timestamp)
        };
        if *bank.get_or_insert(snapshot) != snapshot
            || *timestamp.get_or_insert(snapshot.2) != snapshot.2
        {
            return Err(err("BSC4_SNAPSHOT_BANK"));
        }
    }
    if let Some(chef) = chef {
        if !internal.insert(&chef.position_manager) || chef.cake == chef.weth {
            return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
        }
        tokens.extend([chef.cake.as_str(), chef.weth.as_str()]);
    }
    if !tokens.is_disjoint(&internal) || funds.is_some_and(|f| internal.iter().chain(&tokens).any(|address| {
        address.eq_ignore_ascii_case(f.sender) || address.eq_ignore_ascii_case(f.recipient)
    })) {
        return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
    }
    Ok(())
}

fn validate_mixed_identity(pool: &Pool, chain: &str, funds: Option<Funds<'_>>) -> Result<()> {
    let (pair, v3) = mixed_pair_v3_factories(chain)
        .ok_or_else(|| err("EXACT_OUT_PATH_PROTOCOL"))?;
    let implementation = volatile_deployment(chain).map(|(_, address)| address);
    if pool.chain_key != chain || pool.token0 >= pool.token1 {
        return Err(err("EXACT_OUT_PATH_PROTOCOL"));
    }
    for address in [&pool.pool_id, &pool.token0, &pool.token1] {
        xone_domain::protocols::validate_address(address)?;
        if address == xone_domain::singleton::ZERO_ADDRESS
            || address == pair
            || address == v3
            || Some(address.as_str()) == implementation
            || funds.is_some_and(|f| address.eq_ignore_ascii_case(f.sender)
                || address.eq_ignore_ascii_case(f.recipient))
        {
            return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
        }
    }
    Ok(())
}

/// Pool-local requirements for addressed FAST combinations in a validated
/// snapshot. Caller, amount, peers and ordered state transitions need replay.
pub fn funded_combination_pool(pool: &Pool) -> bool {
    let chain = pool.chain_key.as_str();
    if !xone_protocol_math::capabilities::exact_out_combination_protocols(chain)
        .contains(&pool.protocol.as_str())
        || pool.token_behavior != "standard"
        || pool.pool_id == pool.token0
        || pool.pool_id == pool.token1
    {
        return false;
    }
    let single = std::iter::once(Ok(pool));
    match pool.protocol.as_str() {
        _ if chain == "evm:43114" => validate_avalanche_pools(single, None).is_ok(),
        SLIPSTREAM => validate_slipstream_pools(single, None).is_ok(),
        BSC_LM => validate_lm_pools(single, None).is_ok(),
        _ if validate_mixed_identity(pool, chain, None).is_err() => false,
        "pancake-v2" => pool.has_pancake_v2_swap() && !estimate_only_pool(pool),
        "uniswap-v3" | "pancake-v3" => deployed_v3(pool),
        _ => volatile_family(pool).is_ok(),
    }
}

/// A direct legacy quote can remain available without reserving split capacity.
/// Bind even one-hop branches to their exact deployment before grouping them.
pub fn split_family<'a>(
    edges: &[Edge],
    funded: bool,
    mut lookup: impl FnMut(&str) -> Option<&'a Pool>,
) -> Option<crate::SplitFamily<'a>> {
    use crate::SplitFamily;
    if !funded {
        return Some(SplitFamily::General);
    }
    if edges.iter().any(|edge| edge.protocol == xone_domain::trident::PROFILE) {
        return None;
    }
    let pair = edges.iter().any(|edge| edge.protocol == "pancake-v2"
        || xone_protocol_math::aerodrome::supports_exact_out(&edge.protocol));
    if !pair && !edges.iter().all(|e| matches!(e.protocol.as_str(), "uniswap-v3" | "pancake-v3" | BSC_LM | SLIPSTREAM)) {
        return Some(SplitFamily::General);
    }
    let fallback = (!pair).then_some(SplitFamily::General);
    let Some(first) = edges.first().and_then(|edge| lookup(&edge.pool_id)) else {
        return fallback;
    };
    let chain = first.chain_key.as_str();
    if !funded_mixed_pair_v3_path(chain, edges) && !deployed_v3_path(chain, edges)
        && !funded_pancake_path(chain, edges) && !funded_volatile_path(chain, edges)
    {
        return fallback;
    }
    let mut family = None;
    for edge in edges {
        let Some(pool) = lookup(&edge.pool_id) else { return fallback; };
        if pool.chain_key != chain || edge.protocol != pool.protocol {
            return fallback;
        }
        if !single_pair_profile(chain, &edge.protocol) {
            if !deployed_v3(pool) {
                return fallback;
            }
            continue;
        }
        let deployment = if pool.has_pancake_v2_swap() {
            SplitFamily::PancakeV2
        } else {
            volatile_family(pool).ok()?
        };
        if *family.get_or_insert(deployment) != deployment {
            return None;
        }
    }
    Some(family.unwrap_or(SplitFamily::DeployedV3(chain)))
}

pub fn estimate_only_pool(pool: &Pool) -> bool {
    if pool.protocol == "pancake-v2" {
        return !pool.has_pancake_v2_swap() || pool.validate().is_err();
    }
    if single_pair_profile(&pool.chain_key, &pool.protocol) {
        return pool.token_behavior != "standard"
            || pool.stable.as_ref().and_then(|s| s.raw_balances()).is_none();
    }
    estimate_only_protocol(&pool.protocol)
}

pub const MISSING_V2_SWAP_STATE: &str = "MISSING_V2_SWAP_STATE";
pub const MISSING_RAW_BALANCES: &str = "MISSING_RAW_BALANCES";

/// Diagnostic for admitted reserve snapshots. Never promote the legacy
/// protocol or infer observed balances from the reserves.
pub fn missing_funded_state(pool: &Pool) -> Option<&'static str> {
    use xone_domain::v2_swap;
    use xone_protocol_math::aerodrome::{VELODROME_VOLATILE_PROFILE, VOLATILE_PROFILE};
    if pool.token_behavior != "standard"
        || pool.reserve0.0.is_zero()
        || pool.reserve1.0.is_zero()
        || pool.token0 >= pool.token1
        || pool.pool_id == pool.token0
        || pool.pool_id == pool.token1
        || [&pool.pool_id, &pool.token0, &pool.token1]
            .iter()
            .any(|&address| {
                address == xone_domain::singleton::ZERO_ADDRESS
                    || xone_domain::protocols::validate_address(address).is_err()
            })
    {
        return None;
    }
    // Keep these deployment identities aligned with the Go parser's
    // v2_state_proof and op_stack_v2_state_proof profiles.
    let external =
        |address: &str| address != pool.pool_id && address != pool.token0 && address != pool.token1;
    match (pool.chain_key.as_str(), pool.protocol.as_str()) {
        ("evm:1", "uniswap-v2") | ("evm:56", "pancake-v2") => {
            let pair = pool.v2.as_ref()?;
            let identity = if pool.protocol == "pancake-v2" {
                pair.factory == v2_swap::PANCAKE_FACTORY
                    && pair.code_sha256 == v2_swap::PANCAKE_PAIR_CODE_SHA256
                    && (pool.fee_numerator, pool.fee_denominator) == (25, 10000)
            } else {
                pair.factory == "0x5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f"
                    && pair.code_sha256 == v2_swap::PAIR_CODE_SHA256
                    && (pool.fee_numerator, pool.fee_denominator) == (3, 1000)
            };
            (identity
                && pair.swap.is_none()
                && external(&pair.factory)
                && pool.reserve0.0.bits() <= 112
                && pool.reserve1.0.bits() <= 112)
                .then_some(MISSING_V2_SWAP_STATE)
        }
        ("evm:8453", VOLATILE_PROFILE) | ("evm:10", VELODROME_VOLATILE_PROFILE) => {
            let state = pool.stable.as_ref()?;
            let (factory, implementation) = volatile_deployment(&pool.chain_key)?;
            (state.factory == factory
                && external(factory)
                && state.implementation == implementation
                && external(implementation)
                && state.raw_balance0.is_none()
                && state.raw_balance1.is_none())
            .then_some(MISSING_RAW_BALANCES)
        }
        _ => None,
    }
}

pub fn estimate_only_protocol(protocol: &str) -> bool {
    matches!(
        protocol,
        "uniswap-v2" | "sushiswap-v2" | "pancake-v1" | "pancake-v2" | "aerodrome-slipstream"
    ) || xone_protocol_math::aerodrome::supports_exact_out(protocol)
}

pub fn curve_meta_underlying_edge(edge: &Edge) -> bool {
    use xone_domain::curve_meta_state::{BASE_COINS, BASE_LP};
    edge.protocol == "curve-metausd-direct"
        && edge.from_token.as_deref().is_some_and(|from| {
            from != BASE_LP
                && edge.to != BASE_LP
                && (BASE_COINS.contains(&from) || BASE_COINS.contains(&edge.to.as_str()))
        })
}

pub fn reprices_shared_curve_base(edges: &[Edge]) -> bool {
    edges.iter().position(curve_meta_underlying_edge).is_some_and(|write| {
        edges[write + 1..].iter().any(|edge| edge.protocol == "curve-metausd-direct")
    })
}

pub fn curve_ng_uses_external_state(pool: &Pool) -> bool {
    pool.multi_asset
        .as_ref()
        .and_then(|state| state.curve_ng.as_ref())
        .is_some_and(|ng| {
            !ng.oracle_rates.is_empty()
                || !ng.erc4626_rates.is_empty()
                || !ng.rebasing_token_indices.is_empty()
        })
}

fn singleton_family(protocol: &str) -> Option<&'static str> {
    match protocol {
        "uniswap-v4" | "uniswap-v4-advanced" => Some("uniswap-v4"),
        "pancake-infinity-cl" | "pancake-infinity-cl-advanced" => Some("pancake-infinity-cl"),
        xone_domain::infinity_bin::PROFILE => Some(xone_domain::infinity_bin::PROFILE),
        _ => None,
    }
}

fn singleton_manager(pool: &Pool) -> Option<&str> {
    pool.infinity_bin
        .as_ref()
        .map(|state| state.manager.as_str())
        .or_else(|| pool.singleton_cl.as_ref().map(|state| state.manager.as_str()))
        .or_else(|| pool.singleton_advanced.as_ref().map(|state| state.snapshot.manager.as_str()))
}

fn validate_funds(pools: &BTreeMap<String, Pool>, funds: Funds<'_>) -> Result<()> {
    if pools
        .values()
        .next()
        .is_some_and(|p| p.chain_key.starts_with("solana:"))
    {
        for address in [funds.sender, funds.recipient] {
            xone_domain::raydium::validate_pubkey(address)?;
            for pool in pools.values() {
                if pool.pool_id == address
                    || pool.token0 == address
                    || pool.token1 == address
                    || pool.orca_whirlpool.as_ref().is_some_and(|m| {
                        [
                            &m.program_id,
                            &m.programdata,
                            &m.vault0,
                            &m.vault1,
                            &m.oracle,
                            &m.whirlpools_config,
                        ]
                        .into_iter()
                        .any(|id| id == address)
                            || m.tick_arrays.iter().any(|a| a.address == address)
                            || m.reward_infos.iter().any(|r| {
                                r.mint != "11111111111111111111111111111111"
                                    && (r.mint == address || r.vault == address)
                            })
                    })
                    || pool.raydium_cpmm.as_ref().is_some_and(|m| {
                        [
                            &m.program_id,
                            &m.programdata,
                            &m.vault0,
                            &m.vault1,
                            &m.authority,
                            &m.amm_config,
                        ]
                        .into_iter()
                        .any(|id| id == address)
                    })
                    || pool.raydium_clmm.as_ref().is_some_and(|m| {
                        [
                            &m.program_id,
                            &m.programdata,
                            &m.vault0,
                            &m.vault1,
                            &m.observation,
                            &m.amm_config,
                        ]
                        .into_iter()
                        .any(|id| id == address)
                            || m.tick_arrays.iter().any(|a| a.address == address)
                            || m.bitmap_extension
                                .as_ref()
                                .is_some_and(|e| e.address == address)
                            || m.reward_infos.iter().any(|r| {
                                r.token_mint != "11111111111111111111111111111111"
                                    && (r.token_mint == address || r.token_vault == address)
                            })
                    })
                {
                    return Err(err("EXACT_OUT_UNMODELED_SELF_FUNDING"));
                }
                if let Some(m) = &pool.meteora {
                    if m.internal_accounts(pool)?
                        .iter()
                        .any(|owner| owner == address)
                    {
                        return Err(err("EXACT_OUT_UNMODELED_SELF_FUNDING"));
                    }
                }
            }
        }
        return Ok(());
    }
    for address in [funds.sender, funds.recipient] {
        let address = address.to_ascii_lowercase();
        xone_domain::protocols::validate_address(&address)?;
        if address == xone_domain::singleton::ZERO_ADDRESS {
            return Err(err("EXACT_OUT_FUNDS_REQUIRED"));
        }
        for pool in pools.values() {
            let mut internal = vec![pool.pool_id.as_str()];
            if let Some(s) = &pool.v2 {
                internal.push(&s.factory);
            }
            if let Some(s) = &pool.v3 {
                internal.push(&s.factory);
                if !s.implementation.is_empty() {
                    internal.push(&s.implementation);
                }
            }
            if let Some(s) = &pool.stable {
                if !s.vault.is_empty() {
                    internal.push(&s.vault);
                }
                if !s.factory.is_empty() {
                    internal.push(&s.factory);
                }
                if !s.implementation.is_empty() {
                    internal.push(&s.implementation);
                }
            }
            if let Some(s) = &pool.weighted {
                internal.push(&s.vault);
            }
            if let Some(s) = &pool.multi_asset {
                internal.push(&s.vault);
                if let Some(m) = &s.managed_v2 {
                    internal.extend([m.manager.as_str(), m.protocol_collector.as_str()]);
                }
            }
            if let Some(s) = &pool.singleton_cl {
                internal.push(&s.manager);
            }
            if let Some(s) = &pool.singleton_advanced {
                internal.push(&s.snapshot.manager);
            }
            if let Some(s) = &pool.infinity_bin {
                internal.extend([s.manager.as_str(), s.vault.as_str()]);
            }
            if let Some(s) = &pool.lfj {
                internal.extend([s.factory.as_str(), s.implementation.as_str()]);
            }
            if let Some(s) = &pool.slipstream_context {
                internal.extend([
                    s.core.factory.as_str(),
                    s.core.implementation.as_str(),
                    s.factory_voter.as_str(),
                    s.factory_registry.as_str(),
                    s.gauge.as_str(),
                    s.nft.as_str(),
                    s.swap_fee_module.address.as_str(),
                    s.unstaked_fee_module.address.as_str(),
                ]);
            }
            if let Some(s) = &pool.pancake_lm {
                internal.extend([
                    s.lm.address.as_str(),
                    s.master_chef.address.as_str(),
                    s.core.factory.as_str(),
                ]);
            }
            if let Some(s) = &pool.pancake_bsc_lm {
                internal.extend([
                    s.ledger.lm.address.as_str(),
                    s.ledger.master_chef.address.as_str(),
                    s.ledger.core.factory.as_str(),
                ]);
                internal.extend(s.predecessors.iter().map(|p| p.address.as_str()));
            }
            if internal
                .iter()
                .any(|owner| owner.eq_ignore_ascii_case(&address))
            {
                return Err(err("EXACT_OUT_UNMODELED_SELF_FUNDING"));
            }
        }
    }
    Ok(())
}
fn edge_tokens<'a>(p: &'a Pool, e: &'a Edge) -> Result<(&'a str, &'a str)> {
    if !xone_protocol_math::exact_out::supports_protocol(&p.protocol)
        || e.protocol != p.protocol
        || e.pool_id != p.pool_id
    {
        return Err(err("EXACT_OUT_PATH_PROTOCOL"));
    }
    if p.multi_asset.is_some() {
        let state = p
            .multi_asset
            .as_ref()
            .ok_or_else(|| err("MULTI_ASSET_STATE_REQUIRED"))?;
        let from = e
            .from_token
            .as_deref()
            .ok_or_else(|| err("MULTI_ASSET_PATH_TOKEN_REQUIRED"))?;
        if let (Some(i), Some(j)) = (
            p.curve_meta_underlying_index(from),
            p.curve_meta_underlying_index(&e.to),
        ) {
            if i == j || e.zero_for_one {
                return Err(err("EXACT_OUT_PATH_PROTOCOL"));
            }
            return Ok((from, &e.to));
        }
        if xone_protocol_math::managed_v2_pool::supports_bpt_exact_out(&p.protocol)
            && (from == p.pool_id || e.to == p.pool_id)
        {
            if e.zero_for_one {
                return Err(err("EXACT_OUT_PATH_PROTOCOL"));
            }
            let join = e.to == p.pool_id;
            let underlying = if join { from } else { &e.to };
            let asset = state
                .assets
                .iter()
                .find(|asset| asset.token == underlying)
                .ok_or_else(|| err("EXACT_OUT_PATH_PROTOCOL"))?;
            return Ok(if join {
                (&asset.token, &p.pool_id)
            } else {
                (&p.pool_id, &asset.token)
            });
        }
        let i = state
            .assets
            .iter()
            .position(|a| a.token == from)
            .ok_or_else(|| err("MULTI_ASSET_INPUT_TOKEN"))?;
        let j = state
            .assets
            .iter()
            .position(|a| a.token == e.to)
            .ok_or_else(|| err("MULTI_ASSET_OUTPUT_TOKEN"))?;
        if (p.protocol == "balancer-v2-composable-regular"
            || xone_protocol_math::managed_v2_pool::supports_regular_exact_out(&p.protocol))
            && (state.assets[i].token == p.pool_id || state.assets[j].token == p.pool_id)
        {
            return Err(err(if p.protocol == "balancer-v2-composable-regular" {
                "BALANCER_COMPOSABLE_BPT_REQUIRES_SUPPLY"
            } else {
                "MANAGED_V2_BPT_EXACT_OUT_UNSUPPORTED"
            }));
        }
        if i == j || e.zero_for_one != (i == 0 && j == 1) {
            return Err(err("EXACT_OUT_PATH_PROTOCOL"));
        }
        return Ok((
            state.assets[i].token.as_str(),
            state.assets[j].token.as_str(),
        ));
    }
    if e.from_token.is_some() {
        return Err(err("EXACT_OUT_PATH_PROTOCOL"));
    }
    let pair = if e.zero_for_one {
        (p.token0.as_str(), p.token1.as_str())
    } else {
        (p.token1.as_str(), p.token0.as_str())
    };
    if pair.1 != e.to {
        return Err(err("PATH_OUTPUT_TOKEN_MISMATCH"));
    }
    Ok(pair)
}

/// Reverse targets are recomputed against current physical state; the entire
/// forward replay is committed only when token flow and every bound are valid.
pub fn evaluate_path(
    pools: &mut BTreeMap<String, Pool>,
    edges: &[Edge],
    output: &Amount,
    funds: Funds<'_>,
) -> Result<ExactOutPathQuote> {
    evaluate_path_context(pools, edges, output, Some(funds))
}

pub fn evaluate_path_context(
    pools: &mut BTreeMap<String, Pool>,
    edges: &[Edge],
    output: &Amount,
    funds: Option<Funds<'_>>,
) -> Result<ExactOutPathQuote> {
    let (quote, next_pools) = ExactOutSnapshot::new(pools, funds)?.replay(edges, output)?;
    *pools = next_pools;
    Ok(quote)
}

/// Replay against disposable allocation state. A failed leg drops that state.
pub fn evaluate_path_owned(
    pools: BTreeMap<String, Pool>,
    edges: &[Edge],
    output: &Amount,
    funds: Option<Funds<'_>>,
) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
    let (chain, excluded) = {
        let snapshot = ExactOutSnapshot::new(&pools, funds)?;
        (snapshot.chain.map(str::to_owned), snapshot.excluded)
    };
    replay_exact_out(
        ReplayPools::Owned(pools),
        chain.as_deref(),
        &excluded,
        edges,
        output,
        funds,
        &Cell::default(),
    )
}

pub struct ExactOutSnapshot<'a> {
    pools: &'a BTreeMap<String, Pool>,
    scope: OnceLock<ProbeScope<'a>>,
    chain: Option<&'a str>,
    excluded: BTreeMap<String, String>,
    funds: Option<Funds<'a>>,
}

/// A validated replay that borrows its path until the optimizer retains the quote.
pub struct ExactOutReplay<'a> {
    edges: &'a [Edge],
    quote: ExactOutPathQuote,
}

impl ExactOutReplay<'_> {
    pub fn owned(quote: ExactOutPathQuote) -> Self {
        Self { edges: &[], quote }
    }

    pub fn into_quote(mut self) -> ExactOutPathQuote {
        if self.quote.edges.is_empty() {
            self.quote.tokens.extend(self.edges.iter().map(|edge| edge.to.clone()));
            self.quote.edges = self.edges.to_vec();
        }
        self.quote
    }

    pub fn endpoints(&self) -> Result<(&str, &str)> {
        let sell = self.quote.tokens.first().ok_or_else(|| err("INVALID_PATH"))?;
        let buy = self.edges.last().map(|edge| &edge.to)
            .or_else(|| self.quote.tokens.last()).ok_or_else(|| err("INVALID_PATH"))?;
        Ok((sell, buy))
    }

    pub fn amount_in(&self) -> &Amount {
        &self.quote.amount_in
    }

    pub fn amount_out(&self) -> &Amount {
        &self.quote.amount_out
    }

    pub fn output_target(&self) -> &Amount {
        self.quote.output_target()
    }

    pub fn intermediate_surplus(&self) -> &BTreeMap<String, Amount> {
        &self.quote.intermediate_surplus
    }

    pub fn into_amounts(self) -> (Amount, Amount, BTreeMap<String, Amount>) {
        (self.quote.amount_in, self.quote.amount_out, self.quote.intermediate_surplus)
    }
}

/// Full-snapshot preparation shared by optimizer exact-output probes.
pub struct PreparedExactOutSnapshot {
    scope: super::PreparedScopeIndex,
    chain: Option<String>,
    excluded: BTreeMap<String, String>,
}

impl PreparedExactOutSnapshot {
    pub fn new(pools: &BTreeMap<String, Pool>, funds: Option<Funds<'_>>) -> Result<Self> {
        Self::from_owned(pools.clone(), funds)
    }

    pub fn from_owned(pools: BTreeMap<String, Pool>, funds: Option<Funds<'_>>) -> Result<Self> {
        xone_domain::validate_pool_dependencies(pools.values())?;
        if let Some(funds) = funds {
            validate_funds(&pools, funds)?;
        }
        let mut chain = None;
        for (key, pool) in &pools {
            if key != &pool.pool_id {
                return Err(err("PHYSICAL_POOL_MAP_KEY"));
            }
            if chain
                .as_deref()
                .is_some_and(|c: &str| c != pool.chain_key)
            {
                return Err(err("CROSS_CHAIN_ROUTE"));
            }
            chain = Some(pool.chain_key.clone());
        }
        let excluded = xone_domain::unavailable_pool_reasons(pools.values())?;
        Ok(Self {
            scope: super::PreparedScopeIndex::new(pools),
            chain,
            excluded,
        })
    }

    pub fn scope_for_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a [crate::Edge]>,
    ) -> BTreeMap<String, Pool> {
        self.scope.scope_for_paths(paths)
    }

    pub fn allocation_scope<'a>(
        &self,
        paths: impl Iterator<Item = &'a [Edge]> + Clone,
    ) -> crate::ReplayScope<'_, Self> {
        self.scope.allocation(self, paths)
    }

    pub fn probe_scope(&self, path: &[Edge]) -> crate::ReplayScope<'_, Self> {
        let pools = self.scope_for_paths([path]);
        let excluded = self.blocked_for_scope(&pools);
        crate::ReplayScope::probe(self, pools, excluded)
    }

    pub fn blocked_for_scope(
        &self,
        pools: &BTreeMap<String, Pool>,
    ) -> BTreeMap<String, String> {
        self.excluded
            .iter()
            .filter(|(pool_id, _)| pools.contains_key(*pool_id))
            .map(|(pool_id, reason)| (pool_id.clone(), reason.clone()))
            .collect()
    }

    pub fn replay_owned(
        &self,
        pools: BTreeMap<String, Pool>,
        edges: &[crate::Edge],
        output: &Amount,
        funds: Option<Funds<'_>>,
    ) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
        let excluded = self.check_scope(&pools)?;
        self.replay_owned_with_blocked(pools, &excluded, edges, output, funds)
    }

    pub fn replay_owned_with_blocked(
        &self,
        pools: BTreeMap<String, Pool>,
        excluded: &BTreeMap<String, String>,
        edges: &[crate::Edge],
        output: &Amount,
        funds: Option<Funds<'_>>,
    ) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
        self.replay_deferred(pools, Some(excluded), edges, output, funds)
            .map(|(quote, state)| (quote.into_quote(), state))
    }

    pub(super) fn replay_deferred<'a>(
        &self,
        pools: BTreeMap<String, Pool>,
        excluded: Option<&BTreeMap<String, String>>,
        edges: &'a [Edge],
        output: &Amount,
        funds: Option<Funds<'_>>,
    ) -> Result<(ExactOutReplay<'a>, BTreeMap<String, Pool>)> {
        let checked;
        let excluded = match excluded {
            Some(excluded) => excluded,
            None => {
                checked = self.check_scope(&pools)?;
                &checked
            }
        };
        replay_exact_out_deferred(
            ReplayPools::Owned(pools),
            self.chain.as_deref(),
            excluded,
            edges,
            output,
            funds,
            &Cell::default(),
        )
    }

    pub(super) fn check_scope(
        &self,
        pools: &BTreeMap<String, Pool>,
    ) -> Result<BTreeMap<String, String>> {
        xone_domain::validate_pool_dependencies(pools.values())?;
        let mut excluded = xone_domain::unavailable_pool_reasons(pools.values())?;
        for (pool_id, reason) in &self.excluded {
            if pools.contains_key(pool_id) {
                excluded.entry(pool_id.clone()).or_insert_with(|| reason.clone());
            }
        }
        Ok(excluded)
    }
}

impl<'a> ExactOutSnapshot<'a> {
    pub fn new(pools: &'a BTreeMap<String, Pool>, funds: Option<Funds<'a>>) -> Result<Self> {
        xone_domain::validate_pool_dependencies(pools.values())?;
        if let Some(funds) = funds {
            validate_funds(pools, funds)?;
        }
        let mut chain = None;
        for (key, pool) in pools {
            if key != &pool.pool_id {
                return Err(err("PHYSICAL_POOL_MAP_KEY"));
            }
            if chain.is_some_and(|c| c != pool.chain_key.as_str()) {
                return Err(err("CROSS_CHAIN_ROUTE"));
            }
            chain = Some(pool.chain_key.as_str());
        }
        Ok(Self {
            pools,
            scope: OnceLock::new(),
            chain,
            funds,
            excluded: xone_domain::unavailable_pool_reasons(pools.values())?,
        })
    }

    fn replay(
        &self,
        edges: &[Edge],
        output: &Amount,
    ) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
        if edges.is_empty() || output.0.is_zero() {
            return Err(err("EXACT_OUT_INVALID_PATH"));
        }
        replay_exact_out(
            ReplayPools::Borrowed(self.pools),
            self.chain,
            &self.excluded,
            edges,
            output,
            self.funds,
            &Cell::default(),
        )
    }

    pub fn quote(&self, edges: &[Edge], output: &Amount) -> Result<ExactOutPathQuote> {
        if edges.is_empty() || output.0.is_zero() {
            return Err(err("EXACT_OUT_INVALID_PATH"));
        }
        self.scope.get_or_init(|| ProbeScope::new(self.pools))
            .replay_out(self.chain, &self.excluded, edges, output, self.funds, &Cell::default())
            .map(|(quote, _)| quote)
    }
}

impl ProbeScope<'_> {
    fn replay_out(
        &self,
        chain: Option<&str>,
        excluded: &BTreeMap<String, String>,
        edges: &[Edge],
        output: &Amount,
        funds: Option<Funds<'_>>,
        progress: &Cell<usize>,
    ) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
        replay_exact_out(ReplayPools::Probe(self), chain, excluded, edges, output, funds, progress)
    }
}

fn replay_exact_out(
    pools: ReplayPools<'_, '_>,
    chain: Option<&str>,
    excluded: &BTreeMap<String, String>,
    edges: &[Edge],
    output: &Amount,
    funds: Option<Funds<'_>>,
    progress: &Cell<usize>,
) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
    replay_exact_out_deferred(pools, chain, excluded, edges, output, funds, progress)
        .map(|(quote, state)| (quote.into_quote(), state))
}

fn replay_exact_out_deferred<'a>(
    pools: ReplayPools<'_, '_>,
    chain: Option<&str>,
    excluded: &BTreeMap<String, String>,
    edges: &'a [Edge],
    output: &Amount,
    funds: Option<Funds<'_>>,
    progress: &Cell<usize>,
) -> Result<(ExactOutReplay<'a>, BTreeMap<String, Pool>)> {
    let _math = crate::path_time::start();
    let shared_curve = chain == Some("evm:1")
        && funds.is_none()
        && reprices_shared_curve_base(edges);
    if !shared_curve {
        let (quote, state) = replay_exact_out_attempt(pools, chain, excluded, edges, output, funds, None, progress)?;
        return Ok((ExactOutReplay { edges, quote }, state));
    }
    // Even callers requesting the full post-state only need to copy the
    // shared scope per attempt. Overlay the best successful replay once.
    let (quote, state) = match pools {
        ReplayPools::Probe(scope) => reprice_shared_curve(|curve| {
            replay_exact_out_attempt(
                ReplayPools::Probe(scope), chain, excluded, edges, output, funds, Some(curve), progress,
            )
        }),
        #[cfg(test)]
        ReplayPools::Reference(bank) => reprice_shared_curve(|curve| {
            replay_exact_out_attempt(
                ReplayPools::Reference(bank), chain, excluded, edges, output, funds, Some(curve), progress,
            )
        }),
        full => {
            let (quote, changed) = {
                let scope = ProbeScope::new(full.pools());
                reprice_shared_curve(|curve| {
                    replay_exact_out_attempt(
                        ReplayPools::Probe(&scope), chain, excluded, edges, output, funds, Some(curve), progress,
                    )
                })?
            };
            let mut full = full.into_candidate(edges);
            full.extend(changed);
            Ok((quote, full))
        }
    }?;
    Ok((ExactOutReplay { edges, quote }, state))
}

fn reprice_shared_curve(
    mut attempt: impl FnMut(&mut SharedCurveRepricing) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)>,
) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
    let mut curve = SharedCurveRepricing::default();
    let mut best = None;
    for _ in 0..=MAX_SHARED_CURVE_REPRICINGS {
        if let Err(error) = xone_protocol_math::work_budget::check_traversal_budget() {
            return best.map_or(Err(error), Ok);
        }
        curve.tightening = None;
        let result = attempt(&mut curve);
        match result {
            Ok((quote, state)) => {
                if best.as_ref().is_some_and(|(prior, _)| {
                    // Both attempts borrow the same edges, so their hop-count tie-break is equal.
                    !compare_input_rates(&quote, prior).is_lt()
                }) {
                    break;
                }
                best = Some((quote, state));
                let Some((index, needed)) = curve.tightening.take() else {
                    break;
                };
                curve.targets.insert(index, needed);
            }
            // Once a route settles, a lower proposal cannot replace it
            // unless that proposal also settles and improves the quote.
            Err(_) if best.is_some() => break,
            Err(error) => {
                let Some((index, needed)) = curve.shortfall.take() else {
                    return Err(error);
                };
                curve.targets.insert(index, needed);
            }
        }
    }
    best.ok_or_else(|| err(SHARED_CURVE_REPRICING_LIMIT))
}

#[derive(Default)]
struct SharedCurveRepricing {
    targets: BTreeMap<usize, Amount>,
    shortfall: Option<(usize, Amount)>,
    tightening: Option<(usize, Amount)>,
}

fn replay_exact_out_attempt(
    source: ReplayPools<'_, '_>,
    chain: Option<&str>,
    excluded: &BTreeMap<String, String>,
    edges: &[Edge],
    output: &Amount,
    funds: Option<Funds<'_>>,
    mut curve: Option<&mut SharedCurveRepricing>,
    progress: &Cell<usize>,
) -> Result<(ExactOutPathQuote, BTreeMap<String, Pool>)> {
    let pools = source.pools();
    if edges.is_empty() || output.0.is_zero() {
        return Err(err("EXACT_OUT_INVALID_PATH"));
    }
    if output.0.bits() > 256 {
        return Err(err("AMOUNT_OVERFLOW"));
    }
    if chain.is_some_and(|key| key.starts_with("solana:")) && output.0.bits() > 64 {
        return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
    }
    crate::validate_orca_two_hop_edges(edges)?;
    let mixed_pair = chain.filter(|key| funds.is_some() && funded_mixed_pair_v3_path(key, edges));
    let lm_hops = funds.is_some() && edges.len() > 1 && chain == Some("evm:56")
        && edges.iter().any(|e| e.protocol == BSC_LM)
        && (mixed_pair.is_some() || deployed_v3_path("evm:56", edges));
    if let Some(funds) = funds.filter(|_| lm_hops) {
        validate_bsc_lm_combination(pools, edges.iter(), funds)?;
    }
    let slipstream_hops = funds.is_some() && edges.len() > 1 && chain == Some("evm:8453")
        && edges.iter().any(|e| e.protocol == SLIPSTREAM)
        && (mixed_pair.is_some() || deployed_v3_path("evm:8453", edges));
    if let Some(funds) = funds.filter(|_| slipstream_hops) {
        validate_base_slipstream_combination(pools, edges.iter(), funds)?;
    }
    let lfj_hops = funds.is_some() && edges.len() > 1 && chain == Some("evm:43114")
        && edges.iter().any(|e| e.protocol == LFJ) && avalanche_lfj_path(edges);
    if let Some(funds) = funds.filter(|_| lfj_hops) {
        validate_avalanche_lfj_combination(pools, edges.iter(), funds)?;
    }
    let mixed_v2_v3 = mixed_pair.is_some()
        || (chain.is_some_and(|key| key.starts_with("evm:"))
            && edges.len() <= 8 && mixed_v2_v3_path(edges));
    let aerodrome_estimate = funds.is_none()
        && edges.iter().all(|edge| {
            matches!(
                edge.protocol.as_str(),
                xone_protocol_math::aerodrome::VOLATILE_PROFILE
                    | xone_domain::slipstream_context::PROFILE
            )
        });
    let launch_evm_estimate = funds.is_none() && chain.is_some_and(|chain| {
        let mut path_manager = None;
        for edge in edges.iter().filter(|edge| mixed_estimate_singleton(chain, &edge.protocol)) {
            let manager = pools.get(&edge.pool_id).and_then(singleton_manager);
            if manager.is_none() || path_manager.is_some_and(|prior| Some(prior) != manager) {
                return false;
            }
            path_manager = manager;
        }
        // Multiple Trident legs must use the dedicated BentoBox share path.
        if edges.iter().filter(|edge| edge.protocol == xone_domain::trident::PROFILE).nth(1).is_some() {
            return false;
        }
        let curve_edges = edges
            .iter()
            .enumerate()
            .filter(|(_, edge)| xone_domain::protocols::curve_exact_out_quote(&edge.protocol));
        for (index, edge) in curve_edges {
            // External rate dependencies are pinned at the snapshot. Only
            // the first hop is guaranteed to see them before any swap.
            if index != 0
                && pools
                    .get(&edge.pool_id)
                    .is_some_and(curve_ng_uses_external_state)
            {
                return false;
            }
        }
        // Wallet-free estimates replay each pool against the same snapshot.
        // Funding-specific execution templates still enforce their own path rules.
        edges.iter().all(|edge| mixed_estimate_protocol(chain, &edge.protocol))
    });
    let solana_concentrated = |protocol: &str| {
        xone_protocol_math::orca::supports_profile(protocol)
            || xone_protocol_math::raydium_clmm::supports_profile(protocol)
    };
    let atomic_solana = chain.is_some_and(|key| key.starts_with("solana:"))
        && edges.len() <= 8
        && edges.iter().all(|edge| {
            xone_domain::protocols::solana_atomic_swap_program(&edge.protocol).is_some()
        });
    let launch_solana_estimate = funds.is_none()
        && chain.is_some_and(|key| key.starts_with("solana:"))
        && crate::solana_mixed_estimate_path(edges);
    // Wallet-free estimates replay within one manager family. The factory
    // check below still requires all of its legs to use the same manager.
    let singleton_estimate = funds.is_none()
        && singleton_family(&edges[0].protocol).is_some_and(|family| {
            edges.iter().all(|edge| singleton_family(&edge.protocol) == Some(family))
        });
    let meteora_estimate = funds.is_none()
        && edges.iter().all(|edge| xone_domain::meteora::supports_profile(&edge.protocol));
    if let Some(funds) = funds {
        crate::validate_funded_trident_path(pools, edges, funds)?;
    }
    let trident_share_path = edges.len() > 1
        && pools.get(&edges[0].pool_id).and_then(|pool| pool.trident_constant_product.as_ref())
            .is_some_and(|first| edges.iter().all(|edge| {
                pools.get(&edge.pool_id).and_then(|pool| pool.trident_constant_product.as_ref())
                    .is_some_and(|state| state.bento_box == first.bento_box)
            }));
    let (mut seen, mut token_seen, mut tokens, mut factory) =
        (BTreeSet::new(), BTreeSet::new(), Vec::with_capacity(edges.len() + 1), None);
    let (mut v2_factory, mut v3_factory) = (None, None);
    let volatile_hops = funds.is_some()
        && edges.len() > 1
        && chain.is_some_and(|key| funded_volatile_path(key, edges));
    let pancake_hops = funds.is_some()
        && edges.len() > 1
        && chain.is_some_and(|key| funded_pancake_path(key, edges));
    let funded_pair_hops = volatile_hops || pancake_hops || mixed_pair.is_some() || lm_hops || slipstream_hops;
    let mut pancake_bank = None;
    let mut mixed_timestamp = None;
    let mut volatile_identity = None;
    let mut independent_v2 = edges.len() > 1;
    let mut previous: Option<&str> = None;
    for edge in edges {
        if !seen.insert(&edge.pool_id) {
            return Err(err("EXACT_OUT_REPEATED_PHYSICAL_POOL"));
        }
        if let Some(reason) = excluded.get(&edge.pool_id) {
            return Err(err(reason));
        }
        let pool = pools
            .get(&edge.pool_id)
            .ok_or_else(|| err("MISSING_POOL"))?;
        pool.validate()?;
        independent_v2 &= pool.protocol == xone_domain::v2_swap::PROFILE
            && pool.token_behavior == "standard";
        if mixed_v2_v3 && pool.token_behavior != "standard" {
            return Err(err("EXACT_OUT_PROTOCOL_UNSUPPORTED"));
        }
        if funds.is_some()
            && (estimate_only_pool(pool)
                || (edges.len() != 1
                    && !funded_pair_hops
                    && single_pair_profile(&pool.chain_key, &pool.protocol)))
        {
            return Err(err("EXACT_OUT_PROTOCOL_UNSUPPORTED"));
        }
        if let Some(key) = mixed_pair.filter(|_| !lm_hops && !slipstream_hops) {
            validate_mixed_identity(pool, key, funds)?;
            if !single_pair_profile(key, &pool.protocol) {
                let state = pool.v3.as_ref().ok_or_else(|| err("V3_STATE_REQUIRED"))?;
                if !deployed_v3(pool) {
                    return Err(err("EXACT_OUT_PATH_PROTOCOL"));
                }
                if let Some(oracle) = &state.oracle {
                    if *mixed_timestamp.get_or_insert(oracle.bank_unix_timestamp) != oracle.bank_unix_timestamp {
                        return Err(err("V3_ORACLE_SNAPSHOT_BANK"));
                    }
                }
            }
        }
        if pancake_hops || (mixed_pair.is_some() && pool.protocol == "pancake-v2") {
            // Pool validation pins both code hashes, factory and token ordering.
            // Direct evaluator calls need the same block binding as Snapshot.
            let state = pool.v2.as_ref().and_then(|pair| pair.swap.as_ref())
                .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
            let bank = (state.bank_block_number, &state.bank_block_hash, state.bank_unix_timestamp);
            if *pancake_bank.get_or_insert(bank) != bank
                || *mixed_timestamp.get_or_insert(state.bank_unix_timestamp) != state.bank_unix_timestamp
            {
                return Err(err("V2_SWAP_SNAPSHOT_BANK"));
            }
        }
        if volatile_hops || (mixed_pair.is_some() && pool.stable.is_some()) {
            let identity = volatile_family(pool)?;
            if *volatile_identity.get_or_insert(identity) != identity {
                return Err(err("EXACT_OUT_PATH_PROTOCOL"));
            }
        }
        if mixed_pair.is_none()
            && single_pair_profile(&pool.chain_key, &pool.protocol)
            && funds.is_some_and(|f| [f.sender, f.recipient].into_iter().any(|address| {
                address.eq_ignore_ascii_case(&pool.token0) || address.eq_ignore_ascii_case(&pool.token1)
            }))
        {
            return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
        }
        if pool.trident_constant_product.is_some()
            && edges.len() != 1
            && !trident_share_path
            && !launch_evm_estimate
        {
            return Err(err("TRIDENT_EXACT_OUT_SINGLE_POOL_ONLY"));
        }
        let curve = xone_domain::protocols::curve_exact_out_quote(&pool.protocol);
        // Funded execution remains single-pool because Curve has no generic
        // multi-hop execution template. Wallet-free estimates may span pools.
        let curve_single_pool = curve && !launch_evm_estimate;
        // Only the deployment-checked BSC LM profile can use funded multi-hop.
        let singleton = singleton_family(&pool.protocol).is_some();
        let single_pool_evm = matches!(
            pool.protocol.as_str(),
            "balancer-v2-managed-snapshot"
                | "balancer-v2-managed-fees"
                | "balancer-v2-composable-regular"
                | xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
        ) || (balancer_static_estimate(&pool.protocol) && !launch_evm_estimate)
            || (singleton && !singleton_estimate
                && !(launch_evm_estimate
                    && chain.is_some_and(|key| mixed_estimate_singleton(key, &pool.protocol))))
            || curve_single_pool
            || xone_protocol_math::managed_v2_pool::supports_regular_exact_out(&pool.protocol);
        if (single_pool_evm
            || solana_concentrated(&pool.protocol) && !launch_solana_estimate && !atomic_solana
            || !launch_evm_estimate
                && !lm_hops
                && matches!(
                    pool.protocol.as_str(),
                    BSC_LM | xone_domain::pancake_lm::PROFILE
                )
            || (xone_domain::meteora::supports_profile(&pool.protocol)
                && !meteora_estimate
                && !launch_solana_estimate)
            || matches!(
                pool.protocol.as_str(),
                xone_domain::pump::PROFILE | xone_domain::pump::MIGRATION_PROFILE
            )
            || (xone_domain::pump_amm::supports_profile(&pool.protocol) && !launch_solana_estimate)
            || xone_domain::raydium::adapter(&pool.protocol).is_some()
                && !launch_solana_estimate
                && !atomic_solana
            || pool.protocol == SLIPSTREAM
                && !slipstream_hops
                && !aerodrome_estimate
                && !launch_evm_estimate
            || pool.protocol == LFJ && !launch_evm_estimate && !lfj_hops)
            && edges.len() != 1
        {
            return Err(err(if single_pool_evm {
                if singleton {
                    "EXACT_OUT_SINGLETON_SINGLE_POOL_ONLY"
                } else if curve {
                    "EXACT_OUT_CURVE_SINGLE_POOL_ONLY"
                } else {
                    "EXACT_OUT_BALANCER_SINGLE_POOL_ONLY"
                }
            } else if xone_protocol_math::raydium_clmm::supports_profile(&pool.protocol) {
                "EXACT_OUT_RAYCLMM_SINGLE_POOL_ONLY"
            } else if xone_protocol_math::orca::supports_profile(&pool.protocol) {
                "EXACT_OUT_ORCA_SINGLE_POOL_ONLY"
            } else if pool.protocol == xone_domain::pancake_bsc_lm::PROFILE {
                "EXACT_OUT_BSC4_SINGLE_POOL_ONLY"
            } else if pool.protocol == xone_domain::slipstream_context::PROFILE {
                "EXACT_OUT_SLIPSTREAM_SINGLE_POOL_ONLY"
            } else if xone_domain::pump::supports_curve_profile(&pool.protocol) {
                "EXACT_OUT_PUMP_SINGLE_POOL_ONLY"
            } else if xone_domain::raydium::adapter(&pool.protocol).is_some() {
                "EXACT_OUT_RAYDIUM_SINGLE_POOL_ONLY"
            } else if xone_domain::meteora::supports_profile(&pool.protocol) {
                "EXACT_OUT_METEORA_SINGLE_POOL_ONLY"
            } else if pool.protocol == xone_domain::lfj::PROFILE {
                "EXACT_OUT_LFJ_SINGLE_POOL_ONLY"
            } else {
                "EXACT_OUT_LM_SINGLE_POOL_ONLY"
            }));
        }
        if let (Some(pump), Some(funds)) = (&pool.pump, funds) {
            if funds.sender != pump.user || funds.recipient != pump.user {
                return Err(err("PUMP_DECLARED_USER_REQUIRED"));
            }
        }
        if xone_protocol_math::v3::supports_exact_out(&pool.protocol)
            && !launch_evm_estimate
            && !mixed_v2_v3
            && !lm_hops
            && !slipstream_hops
            && !lfj_hops
            && edges.iter().any(|e| e.protocol != pool.protocol)
        {
            return Err(err("EXACT_OUT_V3_PATH_FAMILY_UNSUPPORTED"));
        }
        let (from, to) = edge_tokens(pool, edge)?;
        if tokens.is_empty() {
            tokens.push(from.to_owned());
            token_seen.insert(from);
        }
        if previous.is_some_and(|token| token != from) {
            return Err(err("PATH_TOKEN_CONTINUITY"));
        }
        if !token_seen.insert(to) {
            return Err(err("EXACT_OUT_PATH_CYCLE_UNSUPPORTED"));
        }
        // edge_tokens binds every output to edge.to, so only the initial token needs a copy.
        debug_assert_eq!(to, edge.to);
        previous = Some(to);
        let current: &str = if let Some(state) = &pool.v2 {
            &state.factory
        } else if let Some(state) = &pool.trident_constant_product {
            &state.factory.address
        } else if xone_protocol_math::aerodrome::supports_exact_out(&pool.protocol) {
            &pool
                .stable
                .as_ref()
                .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?
                .factory
        } else if let Some(manager) = singleton_manager(pool) {
            manager
        } else if pool.protocol == "balancer-v2-stable2" {
            &pool
                .stable
                .as_ref()
                .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?
                .vault
        } else if let Some(state) = &pool.weighted {
            &state.vault
        } else if curve {
            // Quote-only Curve paths may span independent pools. There is no
            // shared deployment address to bind for a multi-hop path.
            if edges.len() == 1 || launch_evm_estimate {
                &pool.pool_id
            } else {
                ""
            }
        } else if let Some(state) = &pool.multi_asset {
            &state.vault
        } else if let Some(state) = &pool.v3 {
            &state.factory
        } else if let Some(state) = &pool.pancake_bsc_lm {
            &state.ledger.core.factory
        } else if let Some(state) = &pool.pancake_lm {
            &state.core.factory
        } else if let Some(state) = &pool.slipstream_context {
            &state.core.factory
        } else if let Some(state) = &pool.lfj {
            &state.factory
        } else if xone_domain::pump_amm::supports_profile(&pool.protocol) {
            xone_domain::pump_amm::PROGRAM
        } else if pool.pump.is_some() {
            xone_domain::pump::PROGRAM
        } else if pool.raydium_clmm.is_some() {
            xone_domain::raydium_clmm::PROGRAM_ID
        } else if pool.orca_whirlpool.is_some() {
            xone_domain::orca::PROGRAM_ID
        } else if pool.raydium_cpmm.is_some() {
            xone_domain::raydium::PROGRAM_ID
        } else if pool.meteora.is_some() {
            xone_domain::meteora::PROGRAM
        } else {
            return Err(err("EXACT_OUT_PATH_PROTOCOL"));
        };
        if slipstream_hops || lfj_hops {
            // Each deployment was pinned above. Cross-factory routes have no
            // single factory address.
            factory = Some(if factory.is_some_and(|f| f != current) { "" } else { current });
        } else if mixed_v2_v3 {
            let family_factory = if pool.protocol == xone_domain::v2_swap::PROFILE
                || single_pair_profile(&pool.chain_key, &pool.protocol)
            {
                &mut v2_factory
            } else {
                &mut v3_factory
            };
            if *family_factory.get_or_insert(current) != current {
                return Err(err("EXACT_OUT_CROSS_FACTORY_UNSUPPORTED"));
            }
            factory = Some("");
        } else if factory.is_some_and(|f| f != current) {
            if !aerodrome_estimate && !launch_evm_estimate && !launch_solana_estimate && !atomic_solana && !trident_share_path
            {
                return Err(err("EXACT_OUT_CROSS_FACTORY_UNSUPPORTED"));
            }
            factory = Some("");
        } else {
            factory = Some(current);
        }
    }
    // A token of one hop may alias a different hop's pool even if both
    // individual pairs are otherwise valid.
    let path_tokens = || tokens.iter().chain(edges.iter().map(|edge| &edge.to));
    if funded_pair_hops && path_tokens().any(|token| seen.contains(token)) {
        return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
    }
    if trident_share_path {
        use xone_protocol_math::trident_constant_product::{required_hop_input, Settlement};
        let mut input = output.clone();
        for (index, edge) in edges.iter().enumerate().rev() {
            progress.set(edges.len() - index);
            let settlement = if index == 0 {
                Settlement::Deposit
            } else if index + 1 == edges.len() {
                Settlement::Withdraw
            } else {
                Settlement::ShareTransfer
            };
            input = required_hop_input(&pools[&edge.pool_id], &input, edge.zero_for_one, settlement)?;
        }
        let factory = factory.unwrap_or_default().to_owned();
        let mut candidate = source.into_candidate(edges);
        let mut trace = crate::ExactInAmountTrace {
            amounts: vec![input.clone()],
            amount_units: Vec::new(),
            intermediate_transfer_fees: BTreeMap::new(),
        };
        let delivered = crate::evaluate_path_in_place(&mut candidate, edges, &input, funds, Some(&mut trace), &Cell::default())?;
        if &delivered < output {
            return Err(err("EXACT_OUT_REPLAY_AMOUNTS_CHANGED"));
        }
        let mut amount_units = vec!["bentobox-share".to_owned(); trace.amounts.len()];
        amount_units[0] = "token-atom".into();
        amount_units[edges.len()] = "token-atom".into();
        return Ok((ExactOutPathQuote {
            edges: Vec::new(), tokens, amounts: trace.amounts, amount_units, amount_in: input,
            target_output: (&delivered != output).then(|| output.clone()), amount_out: delivered,
            split_seed_output: None,
            intermediate_surplus: BTreeMap::new(), intermediate_transfer_fees: BTreeMap::new(), factory,
        }, candidate));
    }
    let mut amounts = vec![Amount::zero(); edges.len() + 1];
    amounts[edges.len()] = output.clone();
    let native_pair = |state: &BTreeMap<String, Pool>, i: usize, target: &Amount| {
        let (first, second) = (&edges[i], &edges[i + 1]);
        xone_protocol_math::orca_two_hop::quote_exact_out(
            (&state[&first.pool_id], first.zero_for_one),
            (&state[&second.pool_id], second.zero_for_one),
            target,
        )
    };
    let solana = chain.is_some_and(|key| key.starts_with("solana:"));
    let hop_funds = |index| {
        funds.map(|funds| Funds {
            sender: funds.sender,
            recipient: if index + 1 == edges.len() {
                funds.recipient
            } else {
                funds.sender
            },
        })
    };
    // Repeated physical pools were rejected above. Standard V2 pairs do not
    // share reserves, but a token can still belong to a managed BPT wallet.
    // Keep transitions local to this attempt, never across split fills.
    let mut v2_tail = (independent_v2 && !path_tokens().any(|token| {
        pools.get(token).and_then(|p| p.multi_asset.as_ref()).is_some_and(|s| s.managed_v2.is_some())
    })).then(|| Vec::with_capacity(edges.len() - 1));
    let mut first_quote = None;
    let mut first_pair = None;
    let mut i = edges.len();
    while i > 0 {
        i -= 1;
        progress.set(edges.len() - i);
        if i > 0 && edges[i - 1].orca_two_hop {
            let pair = native_pair(pools, i - 1, &amounts[i + 1])?;
            amounts[i] = Amount(pair.intermediate_gross.into());
            amounts[i - 1] = pair.first.consumed_in.clone();
            i -= 1;
            if i == 0 {
                // Both pools still have the state used for reverse pricing.
                first_pair = Some(pair);
            }
        } else {
            let p = &pools[&edges[i].pool_id];
            let (quote, exact_in_fallback) = quote_edge(p, &edges[i], &amounts[i + 1], hop_funds(i))?;
            amounts[i] = quote.amount_in.clone();
            if i == 0 {
                // Forward settlement has made no changes before the first hop.
                first_quote = Some((quote, exact_in_fallback));
            } else if let Some(tail) = &mut v2_tail {
                tail.push((quote, exact_in_fallback));
            }
        }
        if let Some(target) = curve.as_ref().and_then(|repair| repair.targets.get(&i)) {
            amounts[i] = target.clone();
        }
        if solana && amounts[i].0.bits() > 64 {
            return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
        }
        if amounts[i].0.bits() > 256 {
            return Err(err("AMOUNT_OVERFLOW"));
        }
    }
    let factory = factory
        .ok_or_else(|| err("EXACT_OUT_FACTORY_REQUIRED"))?
        .to_owned();
    let mut candidate = source.into_candidate(edges);
    let mut intermediate_surplus = BTreeMap::<String, Amount>::new();
    let mut intermediate_transfer_fees = BTreeMap::new();
    let mut native_second = None;
    let mut curve_base_written = false;
    let mut final_exact_in_fallback = false;
    for (i, edge) in edges.iter().enumerate() {
        let token_in = if i == 0 { &tokens[0] } else { &edges[i - 1].to };
        let p = candidate
            .get(&edge.pool_id)
            .ok_or_else(|| err("MISSING_POOL"))?;
        let hop_funds = hop_funds(i);
        let q = if let Some(second) = native_second.take() {
            (second, false)
        } else if edge.orca_two_hop {
            let pair = match first_pair.take() {
                Some(pair) => pair,
                None => native_pair(&candidate, i, &amounts[i + 2])?,
            };
            if pair.intermediate_fee != 0 {
                intermediate_transfer_fees.insert(i, Amount(pair.intermediate_fee.into()));
            }
            native_second = Some(xone_protocol_math::ExactOutSwap {
                amount_in: pair.second.consumed_in,
                amount_out: pair.second.amount_out,
                next_pool: pair.second.next_pool,
            });
            (xone_protocol_math::ExactOutSwap {
                amount_in: pair.first.consumed_in,
                amount_out: Amount(pair.intermediate_gross.into()),
                next_pool: pair.first.next_pool,
            }, false)
        } else if let Some(first) = first_quote.take() {
            first
        } else if let Some(quote) = v2_tail.as_mut().and_then(Vec::pop) {
            quote
        } else {
            quote_edge(p, edge, &amounts[i + 1], hop_funds)?
        };
        let (q, exact_in_fallback) = q;
        if i + 1 == edges.len() && exact_in_fallback {
            final_exact_in_fallback = true;
        }
        let directional_surplus =
            !xone_domain::pump::supports_curve_profile(&p.protocol)
                && !xone_domain::pump_amm::supports_profile(&p.protocol)
                || edge.zero_for_one
                    && (!xone_domain::pump::supports_curve_profile(&p.protocol)
                        || edges.len() == 1);
        let surplus_template = xone_domain::protocols::exact_out_surplus_profile(&p.protocol)
            && directional_surplus;
        if q.amount_in != amounts[i] {
            if funds.is_some() || !curve_base_written || p.protocol != "curve-metausd-direct" {
                return Err(err("EXACT_OUT_REPLAY_AMOUNTS_CHANGED"));
            }
            // The previous leg has already delivered these tokens. A fresh
            // quote may use part of its surplus or leave additional surplus.
            let delivered = &amounts[i].0
                + intermediate_surplus.remove(token_in).unwrap_or_else(Amount::zero).0;
            if q.amount_in.0 > delivered {
                if let Some(repair) = curve.as_mut() {
                    repair.shortfall = Some((i, q.amount_in.clone()));
                }
                return Err(err("EXACT_OUT_REPLAY_AMOUNTS_CHANGED"));
            }
            if q.amount_in < amounts[i] {
                if let Some(repair) = curve.as_mut() {
                    repair.tightening.get_or_insert_with(|| (i, q.amount_in.clone()));
                }
            }
            let remaining = delivered - &q.amount_in.0;
            if !remaining.is_zero() {
                intermediate_surplus.insert(token_in.clone(), Amount::checked(remaining)?);
            }
            amounts[i] = q.amount_in.clone();
        }
        let output_matches = if surplus_template || exact_in_fallback {
            q.amount_out >= amounts[i + 1]
        } else {
            q.amount_out == amounts[i + 1]
        };
        if !output_matches {
            return Err(err("EXACT_OUT_REPLAY_AMOUNTS_CHANGED"));
        }
        if solana && q.amount_out.0.bits() > 64 {
            return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
        }
        if q.amount_out.0.bits() > 256 {
            return Err(err("AMOUNT_OVERFLOW"));
        }
        if i + 1 == edges.len() && (surplus_template || exact_in_fallback) {
            amounts[i + 1] = q.amount_out;
        } else if q.amount_out > amounts[i + 1] {
            intermediate_surplus
                .insert(edge.to.clone(), Amount(q.amount_out.0 - &amounts[i + 1].0));
        }
        crate::propagate_bin_currency(&mut candidate, &q.next_pool);
        crate::shared_vault::propagate(&mut candidate, &q.next_pool)?;
        crate::propagate_curve_meta_base(&mut candidate, &q.next_pool);
        curve_base_written |= curve_meta_underlying_edge(edge);
        crate::bpt_wallets::propagate(
            &mut candidate,
            &q.next_pool,
            token_in,
            &edge.to,
            &q.amount_in,
            &amounts[i + 1],
            hop_funds,
        )?;
        *candidate.get_mut(&edge.pool_id).ok_or_else(|| err("MISSING_POOL"))? = q.next_pool;
    }
    let result = ExactOutPathQuote {
        edges: Vec::new(),
        tokens,
        amount_in: amounts[0].clone(),
        amount_out: amounts[edges.len()].clone(),
        target_output: (final_exact_in_fallback || amounts[edges.len()] != *output)
            .then(|| output.clone()),
        split_seed_output: None,
        amounts,
        amount_units: Vec::new(),
        intermediate_surplus,
        intermediate_transfer_fees,
        factory,
    };
    Ok((result, candidate))
}

pub fn search(
    graph: &Graph,
    pools: &[Pool],
    sell: &str,
    buy: &str,
    output: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
) -> Result<ExactOutSearchResult> {
    search_candidates(
        graph, pools, (sell, buy), output, budget, execution, None, &|_| None, None,
    )
}

/// Stop optional expansion when a full-output path within the input limit is available.
pub fn search_with_refinement_cutoff(
    graph: &Graph,
    pools: &[Pool],
    endpoints: (&str, &str),
    (output, max_input): (&Amount, &Amount),
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: impl Into<crate::SplitRefinement>,
) -> Result<ExactOutSearchResult> {
    search_with_refinement_cutoff_and_exclusions(
        graph, pools, endpoints, (output, max_input), budget, execution, refinement, |_| None,
    )
}

pub fn search_with_refinement_cutoff_and_exclusions(
    graph: &Graph,
    pools: &[Pool],
    endpoints: (&str, &str),
    (output, max_input): (&Amount, &Amount),
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: impl Into<crate::SplitRefinement>,
    exclude: impl Fn(&Pool) -> Option<&'static str>,
) -> Result<ExactOutSearchResult> {
    search_candidates(
        graph,
        pools,
        endpoints,
        output,
        budget,
        execution,
        Some((refinement.into(), max_input)),
        &exclude,
        None,
    )
}

/// Compare complete, fundable paths in sell-token atoms before irreversible
/// pool and candidate pruning. The callback prices one batch at one snapshot.
pub fn search_with_candidate_costs(
    graph: &Graph,
    pools: &[Pool],
    endpoints: (&str, &str),
    (output, max_input): (&Amount, &Amount),
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: impl Into<crate::SplitRefinement>,
    exclude: impl Fn(&Pool) -> Option<&'static str>,
    costs: &mut crate::CandidateCosts<'_, ExactOutPathQuote>,
) -> Result<ExactOutSearchResult> {
    search_candidates(
        graph,
        pools,
        endpoints,
        output,
        budget,
        execution,
        Some((refinement.into(), max_input)),
        &exclude,
        Some(costs),
    )
}

fn search_candidates(
    graph: &Graph,
    pools: &[Pool],
    (sell, buy): (&str, &str),
    output: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: Option<(crate::SplitRefinement, &Amount)>,
    exclude: &dyn Fn(&Pool) -> Option<&'static str>,
    costs: Option<&mut crate::CandidateCosts<'_, ExactOutPathQuote>>,
) -> Result<ExactOutSearchResult> {
    let (result, traversal) = crate::with_candidate_traversal_limit(|| {
        search_candidates_inner(
            graph,
            pools,
            (sell, buy),
            output,
            budget,
            execution,
            refinement,
            exclude,
            costs,
        )
    });
    result.map(|mut result| {
        let traversal = result.supplement.main_traversal(traversal);
        result.traversal_limit_hit |= traversal.is_some_and(|phase| phase.exhausted);
        result.traversal = traversal;
        result.budget_exhausted |= result.traversal_limit_hit;
        if result.budget_exhausted {
            result.missing_direct_state = None;
        }
        result
    })
}

// Reverse search caps each suffix list as it is built. Only two dropped
// quotes can still win a diversity slot when the whole depth is known.
#[derive(Default)]
struct DroppedSuffixes {
    stable: Option<(usize, ExactOutPathQuote)>,
    connected: Option<(usize, ExactOutPathQuote)>,
}

impl DroppedSuffixes {
    fn observe(&mut self, graph: &Graph, quote: ExactOutPathQuote) {
        let (stable, degree) = graph.features(&quote.edges);
        // A dropped stable suffix may be the only way to cover both
        // features if the full, leading and native labels consume three slots.
        let improves = |(old_degree, old): &(usize, ExactOutPathQuote)| {
            degree > *old_degree || (degree == *old_degree && compare_input_rates(&quote, old).is_lt())
        };
        if stable && self.stable.as_ref().is_none_or(improves) {
            self.stable = Some((degree, quote.clone()));
        }
        if degree > 0 && self.connected.as_ref().is_none_or(improves) {
            self.connected = Some((degree, quote));
        }
    }
}

fn search_candidates_inner(
    graph: &Graph,
    pools: &[Pool],
    (sell, buy): (&str, &str),
    output: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: Option<(crate::SplitRefinement, &Amount)>,
    exclude: &dyn Fn(&Pool) -> Option<&'static str>,
    costs: Option<&mut crate::CandidateCosts<'_, ExactOutPathQuote>>,
) -> Result<ExactOutSearchResult> {
    let input_bits = refinement.map_or(0, |(_, max_input)| max_input.0.bits());
    let amount_bits = output.0.bits().max(input_bits);
    if graph.chain_key.starts_with("solana:") && amount_bits > 64 {
        return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
    }
    if amount_bits > 256 {
        return Err(err("AMOUNT_OVERFLOW"));
    }
    if sell == buy
        || output.0.is_zero()
        || !budget.valid()
        || execution.max_pools_per_hop == Some(0)
    {
        return Err(err("EXACT_OUT_SEARCH_BUDGET"));
    }
    execution.check_budget()?;
    let funds = execution.funds;
    let state = execution.index_pools(pools, &graph.chain_key)?;
    xone_domain::validate_pool_dependencies(pools.iter())?;
    if let Some(funds) = funds {
        validate_funds(&state, funds)?;
    }
    let mut excluded = graph.excluded_pools.clone();
    for (pool_id, reason) in xone_domain::unavailable_pool_reasons(pools.iter())? {
        excluded.entry(pool_id).or_insert(reason);
    }
    let mut missing_direct_state = None;
    let mut missing_edges = 0;
    let mut conflicting_pair = false;
    for p in pools {
        execution.check_budget()?;
        let exclusion = exclude(p);
        if let Some(funds) = funds.filter(|_| {
            (p.token0 == sell && p.token1 == buy) || (p.token1 == sell && p.token0 == buy)
        }) {
            let reason = missing_funded_state(p).filter(|_| {
                exclusion.is_none()
                    && !excluded.contains_key(&p.pool_id)
                    && output
                        < if p.token0 == sell {
                            &p.reserve1
                        } else {
                            &p.reserve0
                        }
                    && ![funds.sender, funds.recipient]
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(sell) || a.eq_ignore_ascii_case(buy))
            });
            if reason.is_none() || (missing_edges > 0 && reason != missing_direct_state) {
                conflicting_pair = true;
            } else {
                missing_direct_state = reason;
                missing_edges += 1;
            }
        }
        if let Some(reason) = exclusion {
            excluded
                .entry(p.pool_id.clone())
                .or_insert_with(|| reason.into());
        } else if !xone_protocol_math::exact_out::supports_protocol(&p.protocol)
            || (funds.is_some() && estimate_only_pool(p))
        {
            excluded
                .entry(p.pool_id.clone())
                .or_insert_with(|| "EXACT_OUT_PROTOCOL_UNSUPPORTED".into());
        }
    }
    let split_parts = if refinement.is_some_and(|(limits, _)| limits.max_splits <= 1) {
        1
    } else {
        budget.split_parts
    };
    // Keep the historical full-order retry omission for
    // EXACT_OUT_LIQUIDITY_BOUND. The existing candidate_costs regression
    // requires the original one-candidate budget for an equal-pair full
    // target. Interior targets still enter refinement, and the small-pool
    // capacity_search_regressions case proves the nearby max-delivery points
    // produce the 3+6 split with total input 11.
    let retry_capacity = |error: &xone_domain::Error, amount: &Amount| {
        split_parts > 1
            && capacity_limited(error)
            && (error.0 != "EXACT_OUT_LIQUIDITY_BOUND" || amount != output)
    };
    let probe = Amount((&output.0 / split_parts).max(num_bigint::BigUint::one()));
    let mut interior_targets = Vec::new();
    if &probe < output {
        interior_targets.push(probe.clone());
    }
    let mut previous = probe.clone();
    for part in 2..split_parts {
        let target = Amount(&output.0 * part / split_parts);
        if target > previous && &target < output {
            previous = target.clone();
            interior_targets.push(target);
        }
    }
    let balanced_targets =
        crate::balanced_split_probes(&interior_targets, output).collect::<Vec<_>>();
    let chain = Some(graph.chain_key.as_str());
    let repricing_limit_hit = Cell::new(false);
    let failure = crate::deferred::Failure::default();
    let mut misses = crate::deferred::Misses::default();
    let scope = ProbeScope::new(&state);
    let probe_path = |edges: &[Edge], amount: &Amount, signed: bool| -> Result<ExactOutPathQuote> {
        failure.hop.set(0);
        if signed {
            validate_singleton_execution_amount(amount)?;
        }
        let result = scope.replay_out(chain, &excluded, edges, amount, funds, &failure.hop)
            .inspect_err(|e| failure.observe(e))
            .map(|(quote, _)| quote);
        if matches!(&result, Err(error) if error.0 == SHARED_CURVE_REPRICING_LIMIT) {
            repricing_limit_hit.set(true);
        }
        let quote = result?;
        if signed {
            validate_singleton_execution_amount(&quote.amount_in)?;
            validate_singleton_execution_amount(&quote.amount_out)?;
        }
        Ok(quote)
    };
    let mut queue = VecDeque::from([(buy.to_owned(), Vec::<Edge>::new(), vec![buy.to_owned()], false)]);
    let mut next_tokens = Vec::new();
    let mut next_labels = BTreeMap::<String, Vec<ExactOutPathQuote>>::new();
    let mut alternatives = BTreeMap::<String, DroppedSuffixes>::new();
    let mut native_suffixes = BTreeMap::<String, Vec<(Vec<Edge>, Vec<String>)>>::new();
    let mut full_order_suffixes = BTreeMap::<String, ExactOutPathQuote>::new();
    let mut dropped_labels = 0;
    let label_limit = budget.max_candidates.max(4);
    let mut refinement_deadline_hit = false;
    // Independently priced shards do not establish a jointly fundable allocation.
    let cutoff_reached = |full: Option<&ExactOutPathQuote>| {
        refinement.is_some_and(|(limits, max_input)| {
            full.is_some_and(|path| &path.amount_in <= max_input)
                && Instant::now() >= limits.cutoff
        })
    };
    let (mut candidates, mut expansions, mut evaluations, mut exhausted, mut fallback) =
        (Vec::new(), 0, 0, false, None::<ExactOutPathQuote>);
    let mut pool_limit_hit = false;
    let mut continuation_check = crate::ContinuationCheck {
        graph,
        execution: &execution,
        excluded: &excluded,
        target: sell,
        reverse: true,
        remaining: budget.max_expansions,
    };
    let mut full_quote_over_input_limit = false;
    let mut signed_limit_hit = false;
    let mut ticks = crate::TickCoverage::default();
    let mut split_rate_budget = crate::SplitRateProbeBudget::default();
    enum Continuation {
        Priced(ExactOutPathQuote, Option<ExactOutPathQuote>),
        NativeOnly(Vec<Edge>, Vec<String>),
    }
    'search: while let Some((token, edges, tokens, requires_native_pair)) = queue.pop_front() {
        execution.check_deadline()?;
        let mut continuations = Vec::new();
        let mut terminal_pools = BTreeSet::new();
        let mut full_terminal = false;
        let neighbors = graph
            .incoming
            .get(&token)
            .into_iter()
            .flat_map(|edges| edges.iter());
        let terminal = graph.edges_between_entries(sell, &token).iter();
        let continuation_limit = if edges.len() + 1 < budget.max_hops {
            usize::MAX
        } else {
            0
        };
        let remaining = neighbors
            .filter(|(from, _)| from != sell)
            .take(continuation_limit);
        for (from, edge) in terminal.chain(remaining) {
            execution.check_deadline()?;
            if excluded.contains_key(&edge.pool_id) {
                continue;
            }
            if cutoff_reached(fallback.as_ref()) {
                refinement_deadline_hit = true;
                break 'search;
            }
            let pool = state.get(&edge.pool_id).ok_or_else(|| err("MISSING_POOL"))?;
            if curve_ng_uses_external_state(pool)
                && (from != sell || (funds.is_some() && !edges.is_empty()))
            {
                // A reverse suffix using external rates cannot take a prefix.
                continue;
            }
            if expansions >= budget.max_expansions {
                exhausted = true;
                break;
            }
            expansions += 1;
            let can_pair = edges
                .first()
                .is_some_and(|next| crate::can_pair_orca(edge, next));
            if requires_native_pair && !can_pair {
                continue;
            }
            let next_pool = edges.first().map(|next| {
                state.get(&next.pool_id).ok_or_else(|| err("MISSING_POOL"))
            }).transpose()?;
            if let Some(next_pool) = next_pool {
                let family = singleton_family(&pool.protocol);
                let next_family = singleton_family(&next_pool.protocol);
                let chain = &graph.chain_key;
                let mixed_singleton = funds.is_none()
                    && ((mixed_estimate_singleton(chain, &pool.protocol) && next_family.is_none())
                        || (mixed_estimate_singleton(chain, &next_pool.protocol) && family.is_none()))
                    && mixed_estimate_protocol(chain, &pool.protocol)
                    && mixed_estimate_protocol(chain, &next_pool.protocol);
                if (family.is_some() || next_family.is_some())
                    && !mixed_singleton
                    && (funds.is_some() || family != next_family
                        || singleton_manager(pool) != singleton_manager(next_pool))
                {
                    continue;
                }
            }
            if !xone_protocol_math::exact_out::supports_pair(pool, from, &edge.to) {
                continue;
            }
            let (source, target) = edge_tokens(pool, edge)?;
            if source != from.as_str() || target != token.as_str() {
                return Err(err("EXACT_OUT_GRAPH_TOKEN_BINDING"));
            }
            if tokens.contains(from) || edges.iter().any(|e| e.pool_id == edge.pool_id) {
                continue;
            }
            let can_pair = can_pair
                && edges.first().is_some_and(|next| crate::can_quote_orca_pair(&state, edge, next));
            if requires_native_pair && !can_pair {
                continue;
            }
            if execution.max_pools_per_hop == Some(1)
                && from != sell
                && full_terminal
                && !terminal_pools.contains(edge.pool_id.as_str())
            {
                pool_limit_hit = true;
                continue;
            }
            if !continuation_check.may_finish(from, edge, &tokens, &edges, budget.max_hops)? {
                continue;
            }
            let mut next_edges = Vec::with_capacity(edges.len() + 1);
            next_edges.push(edge.clone());
            next_edges.extend(edges.iter().cloned());
            let paired = can_pair.then(|| {
                let mut paired = next_edges.clone();
                paired[0].orca_two_hop = true;
                paired
            });
            let mut variants = [(!requires_native_pair).then_some(next_edges), paired];
            if variants[1].is_some() && crate::orca_uses_token_2022(pool, !edge.zero_for_one) {
                variants.swap(0, 1);
            }
            for (variant, next_edges) in variants.into_iter().flatten().enumerate() {
                failure.reset();
                if evaluations >= budget.max_expansions {
                    exhausted = true;
                    break 'search;
                }
                // A native-only suffix skipped the standalone evaluation, so
                // the graph edge's expansion already covers its paired probe.
                if variant > 0 && !requires_native_pair {
                    if expansions >= budget.max_expansions {
                        exhausted = true;
                        break;
                    }
                    expansions += 1;
                }
                evaluations += 1;
                let signed = from == sell
                    && funds.is_some()
                    && uses_singleton_signed_execution(&next_edges);
                let probe = |amount: &Amount| probe_path(&next_edges, amount, signed);
                let mut capacity_limit: Option<&Amount> = None;
                let full_probe = probe(output);
                if from == sell {
                    ticks.observe(&full_probe);
                }
                let full = match full_probe {
                    Ok(quote) => Some(quote),
                    Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => continue,
                    Err(error) => {
                        if error.0 == SINGLETON_EXECUTION_AMOUNT_RANGE {
                            signed_limit_hit = true;
                        }
                        if retry_capacity(&error, &output) {
                            capacity_limit = Some(output);
                        }
                        None
                    }
                };
                let stop_after_full = from == sell && cutoff_reached(full.as_ref());
                let mut proposed = full.clone();
                let mut rate_probe = None;
                if !stop_after_full {
                    let full_is_usable = full.as_ref().is_some_and(|path| {
                        from != sell
                            || refinement.is_none_or(|(_, max_input)| &path.amount_in <= max_input)
                    });
                    if split_parts > 1 && !full_is_usable && full.is_some() {
                        capacity_limit = Some(output);
                    }
                    let mut small = interior_targets.iter();
                    let mut balanced = balanced_targets.iter().copied();
                    let mut resizable_probe = None;
                    while let Some(target) = if full_is_usable {
                        // The smallest shard may be below a protocol's
                        // minimum. Keep the full quote and try larger shards
                        // until a useful rate is observed or the budget ends.
                        small.next()
                    } else {
                        balanced.next()
                    } {
                        execution.check_deadline()?;
                        if evaluations >= budget.max_expansions {
                            exhausted = true;
                            break;
                        }
                        if cutoff_reached(fallback.as_ref()) {
                            refinement_deadline_hit = true;
                            // Record the full-order result before stopping refinement.
                            break;
                        }
                        evaluations += 1;
                        let quote = || probe(target);
                        let result = if full_is_usable {
                            split_rate_budget.probe(quote)
                        } else {
                            quote()
                        };
                        let partial = match result {
                            Ok(quote) => quote,
                            Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => break,
                            Err(error) => {
                                if retry_capacity(&error, target) {
                                    capacity_limit = Some(capacity_limit.map_or(target, |previous| previous.min(target)));
                                }
                                continue;
                            }
                        };
                        if from == sell
                            && refinement
                                .is_some_and(|(_, max_input)| &partial.amount_in > max_input)
                        {
                            if split_parts > 1 {
                                capacity_limit = Some(capacity_limit.map_or(target, |previous| previous.min(target)));
                            }
                            // A valid quote can still exceed the order's funding cap.
                            // Keep looking for a smaller executable allocation.
                            if resizable_probe.as_ref().is_none_or(|old| {
                                compare_input_rates(&partial, old).is_lt()
                            }) {
                                resizable_probe = Some(partial);
                            }
                            continue;
                        }
                        if !full_is_usable
                            || proposed.as_ref().is_none_or(|best| {
                                compare_input_rates(&partial, best).is_lt()
                            })
                        {
                            proposed = Some(partial);
                        }
                        if !full_is_usable {
                            if let Some(upper) = capacity_limit.filter(|&upper| from == sell && upper > target) {
                                let refined = refine_capacity(target, upper, |amount| {
                                    if evaluations >= budget.max_expansions {
                                        exhausted = true;
                                        return Ok(CapacityProbe::Stop);
                                    }
                                    if cutoff_reached(fallback.as_ref()) {
                                        refinement_deadline_hit = true;
                                        return Ok(CapacityProbe::Stop);
                                    }
                                    execution.check_deadline()?;
                                    evaluations += 1;
                                    Ok(match split_rate_budget.probe(|| probe(amount)) {
                                        Ok(quote) if refinement.is_none_or(|(_, max_input)| &quote.amount_in <= max_input) => {
                                            CapacityProbe::Filled(quote)
                                        }
                                        Ok(_) => CapacityProbe::Limit,
                                        Err(error) => capacity_probe_error(&error),
                                    })
                                })?;
                                if let Some((_, quote)) = refined {
                                    if proposed.as_ref().is_some_and(|smaller| compare_input_rates(smaller, &quote).is_lt()) {
                                        rate_probe = proposed.take();
                                    }
                                    proposed = Some(quote);
                                }
                                break;
                            }
                            // A balanced shard establishes feasibility. One
                            // larger probe can reveal capacity needed for an
                            // uneven split without a linear search of the grid.
                            let index = interior_targets.partition_point(|amount| amount <= target);
                            if let Some(larger) = interior_targets.get(index) {
                                if evaluations >= budget.max_expansions {
                                    exhausted = true;
                                    break;
                                }
                                if cutoff_reached(fallback.as_ref()) {
                                    refinement_deadline_hit = true;
                                    break;
                                }
                                execution.check_deadline()?;
                                evaluations += 1;
                                if let Ok(quote) = probe(larger) {
                                    let smaller_has_better_rate = proposed.as_ref().is_some_and(|smaller| {
                                        compare_input_rates(smaller, &quote).is_lt()
                                    });
                                    if from == sell {
                                        if refinement.is_none_or(|(_, max_input)| &quote.amount_in <= max_input) {
                                            if smaller_has_better_rate {
                                                rate_probe = proposed.take();
                                            }
                                            proposed = Some(quote);
                                        }
                                    } else if !smaller_has_better_rate {
                                        // A suffix competes with other paths
                                        // from this intermediate token by rate.
                                        // The sell-token input cap applies only
                                        // after the remaining hops are added.
                                        proposed = Some(quote);
                                    }
                                }
                            }
                        }
                        break;
                    }
                    let within_input_limit = |quote: &ExactOutPathQuote| {
                        from != sell
                            || refinement.is_none_or(|(_, max_input)| &quote.amount_in <= max_input)
                    };
                    if let Some(upper) = capacity_limit.filter(|_| {
                        !exhausted
                            && !refinement_deadline_hit
                            && !proposed.as_ref().is_some_and(within_input_limit)
                    }) {
                        let found = refine_capacity(&Amount::zero(), upper, |amount| {
                            if evaluations >= budget.max_expansions {
                                exhausted = true;
                                return Ok(CapacityProbe::Stop);
                            }
                            if cutoff_reached(fallback.as_ref()) {
                                refinement_deadline_hit = true;
                                return Ok(CapacityProbe::Stop);
                            }
                            execution.check_deadline()?;
                            evaluations += 1;
                            Ok(match split_rate_budget.probe(|| probe(amount)) {
                                Ok(quote) if within_input_limit(&quote) => {
                                    CapacityProbe::Filled(quote)
                                }
                                Ok(_) => CapacityProbe::Limit,
                                Err(error) => capacity_probe_error(&error),
                            })
                        })?;
                        if let Some((_, quote)) = found {
                            proposed = Some(quote);
                        }
                    }
                    if from == sell && !full_is_usable
                        && proposed.as_ref().is_none_or(|candidate| {
                            refinement.is_some_and(|(_, max_input)| &candidate.amount_in > max_input)
                        })
                    {
                        // A quote that only covers this smaller target can
                        // still supply the final shard after exact repricing.
                        proposed = resizable_probe.or(proposed);
                    }
                }
                if proposed.is_none() && split_parts > 1 && !exhausted && !refinement_deadline_hit {
                    misses.record(from, &next_edges, &failure, &continuation_check);
                }
                if from == sell {
                    full_quote_over_input_limit |= full.as_ref().is_some_and(|quote| {
                        refinement.is_some_and(|(_, max_input)| &quote.amount_in > max_input)
                    });
                    // Reserve a candidate slot only for a full order the caller
                    // can fund. Its split-size probe can still compete below.
                    let fundable_full = full.as_ref().filter(|q| {
                        refinement.is_none_or(|(_, max_input)| &q.amount_in <= max_input)
                    });
                    if let Some(q) = fundable_full {
                        if fallback
                            .as_ref()
                            .is_none_or(|best| compare_input_rates(q, best).is_lt())
                        {
                            fallback = Some(q.clone());
                        }
                    }
                    // A single-path order cannot resize an unaffordable quote.
                    if let Some(candidate) = proposed.filter(|candidate| {
                        split_parts > 1
                            || refinement
                                .is_none_or(|(_, max_input)| &candidate.amount_in <= max_input)
                    }) {
                        if execution.max_pools_per_hop.is_some() {
                            terminal_pools.insert(edge.pool_id.as_str());
                        }
                        full_terminal |= fundable_full.is_some();
                        let whole = if fundable_full.is_some() { full } else { None };
                        candidates.push((candidate, whole, rate_probe));
                    }
                    if stop_after_full {
                        refinement_deadline_hit = true;
                        break 'search;
                    }
                } else if let Some(label) = proposed {
                    continuations.push((from, edge, Continuation::Priced(label, full)));
                } else if !requires_native_pair
                    && edges.len() + 2 <= budget.max_hops
                    && next_edges.first().is_some_and(|first| {
                        !first.orca_two_hop
                            && first.from_token.is_none()
                            && xone_domain::orca::supports_swap_profile(&first.protocol)
                            && (edges.len() + 2 < budget.max_hops
                                || graph.edges_between(sell, from).any(|previous| {
                                    !excluded.contains_key(&previous.pool_id)
                                        && next_edges
                                            .iter()
                                            .all(|edge| edge.pool_id != previous.pool_id)
                                        && crate::can_quote_orca_pair(&state, previous, first)
                                }))
                    })
                {
                    // An unfunded intermediate account can prevent this suffix
                    // from quoting alone. The preceding Orca hop may transfer
                    // directly between the vaults of the same two-hop instruction.
                    let path_tokens = std::iter::once(from.clone())
                        .chain(tokens.iter().cloned())
                        .collect();
                    continuations.push((
                        from,
                        edge,
                        Continuation::NativeOnly(next_edges, path_tokens),
                    ));
                }
                if exhausted || refinement_deadline_hit {
                    break 'search;
                }
            }
        }
        if exhausted {
            break;
        }
        let retained = execution.max_pools_per_hop.map(|limit| {
            let (retained, limited) = crate::retain_continuation_pools(
                graph,
                continuations.iter().map(|(from, edge, continuation)| {
                    let (full_amount, rate) = match continuation {
                        Continuation::Priced(label, full) => (
                            full.as_ref().map(|q| &q.amount_in),
                            Some((label.output_target(), &label.amount_in)),
                        ),
                        Continuation::NativeOnly(..) => (None, None),
                    };
                    crate::ContinuationProbe {
                        token: from,
                        stable: crate::diversity::stable(&edge.protocol),
                        pool: &edge.pool_id,
                        full_amount,
                        rate,
                        native_only: rate.is_none(),
                    }
                }),
                &terminal_pools,
                crate::continuation_slots(limit, terminal_pools.len(), full_terminal),
                true,
            );
            pool_limit_hit |= limited;
            retained
        });
        for (from, edge, continuation) in continuations {
            if retained
                .as_ref()
                .is_some_and(|pools| !pools.contains(&edge.pool_id))
            {
                continue;
            }
            match continuation {
                Continuation::Priced(label, full) => {
                    if let Some(full) = full {
                        if full_order_suffixes
                            .get(from)
                            .is_none_or(|best| compare_input_rates(&full, best).is_lt())
                        {
                            full_order_suffixes.insert(from.clone(), full);
                        }
                    }
                    let labels = next_labels.entry(from.clone()).or_insert_with(|| {
                        next_tokens.push(from.clone());
                        Vec::new()
                    });
                    let position = labels
                        .partition_point(|existing| !compare_input_rates(existing, &label).is_gt());
                    let dropped = if position < label_limit {
                        labels.insert(position, label);
                        if labels.len() > label_limit { labels.pop() } else { None }
                    } else {
                        Some(label)
                    };
                    if let Some(quote) = dropped {
                        alternatives.entry(from.clone()).or_default().observe(graph, quote);
                        dropped_labels += 1;
                    }
                }
                Continuation::NativeOnly(edges, tokens) => {
                    let suffixes = native_suffixes.entry(from.clone()).or_default();
                    if suffixes.len() < label_limit {
                        suffixes.push((edges, tokens));
                        next_labels.entry(from.clone()).or_insert_with(|| {
                            next_tokens.push(from.clone());
                            Vec::new()
                        });
                    } else {
                        dropped_labels += 1;
                    }
                }
            }
        }
        if queue.is_empty() {
            for token in next_tokens.drain(..) {
                execution.check_deadline()?;
                if cutoff_reached(fallback.as_ref()) {
                    refinement_deadline_hit = true;
                    break 'search;
                }
                let mut labels = next_labels.remove(&token).unwrap_or_default();
                let suffixes = native_suffixes.remove(&token).unwrap_or_default();
                // Standalone prices cannot rank a suffix that only settles
                // as part of a native instruction. Keep one slot for it.
                let priced_limit = label_limit - usize::from(!suffixes.is_empty());
                dropped_labels += labels.len().saturating_sub(priced_limit);
                let mut full_slot = None;
                if let Some(full) = full_order_suffixes.remove(&token) {
                    full_slot = labels.iter().take(priced_limit).position(|label| label.edges == full.edges);
                    if full_slot.is_none() {
                        // This suffix already counts as dropped. Swapping it
                        // for another label leaves the drop count unchanged.
                        labels.retain(|label| label.edges != full.edges);
                        let index = (priced_limit - 1).min(labels.len());
                        labels.insert(index, full);
                        full_slot = Some(index);
                    }
                }
                if let Some(extra) = alternatives.remove(&token) {
                    for (_, quote) in extra.stable.into_iter().chain(extra.connected) {
                        if !labels.iter().any(|other| other.edges == quote.edges) {
                            labels.push(quote);
                        }
                    }
                }
                crate::diversity::reserve(
                    graph, &execution, &mut labels, priced_limit, None,
                    |i, _| i == 0 || Some(i) == full_slot,
                    |path| &path.edges, |_| true,
                )?;
                labels.truncate(priced_limit);
                let remaining_labels = label_limit.saturating_sub(labels.len());
                queue.extend(
                    labels
                        .into_iter()
                        .map(|path| (token.clone(), path.edges, path.tokens, false)),
                );
                dropped_labels += suffixes.len().saturating_sub(remaining_labels);
                queue.extend(suffixes.into_iter().take(remaining_labels)
                    .map(|(edges, tokens)| (token.clone(), edges, tokens, true)));
            }
        }
    }
    execution.check_deadline()?;
    let mut ranking = crate::gas_ranking::Ranking::default();
    if let (Some(costs), Some((limits, _))) = (costs, refinement) {
        if crate::gas_ranking::would_prune(&candidates, budget, &execution, true, |p| &p.0.edges)? {
            ranking = crate::gas_ranking::rank(
                candidates.iter().map(|(_, q, _)| q.as_ref()),
                costs,
                |q| &q.edges,
                |q| &q.amount_in,
                true,
                &execution,
                limits.cutoff,
            )?;
            execution.check_deadline()?;
        }
    }
    if execution.max_pools_per_hop.is_some() {
        let fundable_probe = |candidate: &ExactOutPathQuote| {
            refinement.is_none_or(|(_, max_input)| &candidate.amount_in <= max_input)
        };
        pool_limit_hit |= crate::retain_completed_pools(
            graph,
            &mut candidates,
            &execution,
            true,
            |candidate| &candidate.0.edges,
            |candidate| candidate.1.as_ref(),
            compare_input_rates,
            |a, b| {
                fundable_probe(&b.0).cmp(&fundable_probe(&a.0)).then_with(|| {
                    compare_input_rates(a.2.as_ref().unwrap_or(&a.0), b.2.as_ref().unwrap_or(&b.0))
                })
            },
            &ranking,
        )?;
        fallback = candidates
            .iter()
            .filter_map(|(_, whole, _)| whole.as_ref())
            .min_by(|a, b| compare_input_rates(a, b))
            .cloned();
    }
    let mut candidates: Vec<_> = candidates
        .into_iter()
        .map(|(quote, whole, rate)| {
            // A small shard can have a better rate without being a capacity
            // limit. Rank by that probe, but preserve the full fill already
            // priced within the cap for pair selection and single-route seeds.
            if let Some(full) = whole {
                (full, rate.or(Some(quote)))
            } else {
                (quote, rate)
            }
        })
        .collect();
    let empty_truncated = candidates.is_empty()
        && (exhausted || pool_limit_hit || dropped_labels > 0 || refinement_deadline_hit);
    if candidates.is_empty() {
        execution.check_budget()?;
        if !empty_truncated && full_quote_over_input_limit {
            return Err(err("EXACT_OUT_MAX_INPUT"));
        }
        if !empty_truncated && signed_limit_hit {
            return Err(err(SINGLETON_EXECUTION_AMOUNT_RANGE));
        }
    }
    let fundable = |candidate: &ExactOutPathQuote| {
        refinement.is_none_or(|(_, max_input)| &candidate.amount_in <= max_input)
    };
    // Keep useful, fundable shards ahead of probes that would need a smaller
    // allocation to fit the user's input limit.
    candidates.sort_by(|(a, a_rate), (b, b_rate)| {
        fundable(b)
            .cmp(&fundable(a))
            .then_with(|| compare_input_rates(a_rate.as_ref().unwrap_or(a), b_rate.as_ref().unwrap_or(b)))
    });
    let mut candidates: Vec<_> = candidates.into_iter().map(|(quote, _)| quote).collect();
    crate::retain_unique_ranked_routes(
        &mut candidates,
        |candidate| &candidate.edges,
        |candidate| fundable(candidate).then(|| candidate.output_target()),
    );
    // Reorder only full orders with a comparable cost. Split probes keep
    // their original positions and compete on their actual output targets.
    ranking.order_full(&mut candidates, |q| &q.edges);
    if ranking.applied() && budget.max_candidates == 1 {
        // Only a full route already within max_input can occupy the sole
        // fallback slot. The native fee changes ranking, not the swap limit.
        fallback = candidates.iter()
            .filter(|q| q.output_target() == output && fundable(q))
            .min_by(|a, b| ranking.compare(&a.edges, &b.edges).then_with(|| compare_input_rates(a, b)))
            .cloned();
    }
    let fallback_rank = fallback.as_ref().and_then(|full| {
        candidates
            .iter()
            .position(|candidate| candidate.edges == full.edges)
    });
    if let Some(rank) = fallback_rank {
        candidates.remove(rank);
    }
    let remaining = budget.max_candidates - usize::from(fallback.is_some());
    let mut search_work_limit_hit = exhausted || repricing_limit_hit.get();
    let candidate_limit_dropped = candidates.len().saturating_sub(remaining);
    let mut retained_cover = BTreeMap::new();
    let truncated = candidate_limit_dropped > 0;
    let max_splits = refinement.map_or(usize::MAX, |(limits, _)| limits.max_splits);
    let split_enabled = split_parts > 1 && max_splits > 1 && budget.max_candidates > 1;
    let refine_split = candidates.len() + usize::from(fallback.is_some()) > 1 && refinement.is_some();
    exhausted |= truncated;
    if split_enabled && (truncated || refine_split) {
        let requires_first = |edges: &[Edge]| {
            edges.iter().any(|edge| {
                state.get(&edge.pool_id).is_some_and(curve_ng_uses_external_state)
            })
        };
        // A complete candidate list can still lack a fundable full fill.
        // Use the same fallback requirement as the path probe loop.
        let capacity_cutoff = || cutoff_reached(fallback.as_ref());
        if capacity_cutoff() {
            refinement_deadline_hit = true;
        } else if truncated || fallback.is_none() {
            let mut partial_inputs = BTreeMap::new();
            // Try compatible deployments in candidate order.
            let family_of = |path: &ExactOutPathQuote| {
                split_family(&path.edges, funds.is_some(), |id| state.get(id))
            };
            let mut families = Vec::new();
            for family in candidates.iter().filter_map(family_of).map(crate::SplitFamily::group) {
                if !families.contains(&family) {
                    families.push(family);
                }
            }
            let mut capacity = Ok(None);
            let mut split_capacity_termination = crate::SplitCapacityTermination::Complete;
            for family in families {
                capacity = crate::prioritize_split_capacity_with_reason(
                    &mut candidates,
                    &state,
                    (remaining, max_splits),
                    output,
                    refinement.map(|(_, max_input)| max_input),
                    |candidate| {
                        family.accepts(family_of(candidate))
                            .then(|| (candidate.output_target(), &candidate.amount_in))
                    },
                    |candidate| &candidate.edges,
                    requires_first,
                    || {
                        execution.check_deadline()?;
                        if capacity_cutoff() {
                            return Err(err(crate::CAPACITY_REFINEMENT_CUTOFF));
                        }
                        Ok(())
                    },
                    |candidate, amount, available| {
                        let key = (candidate.edges.clone(), amount.clone());
                        if let Some(input) = partial_inputs.get(&key) {
                            return Ok(matches!(input, Some(input) if input <= available));
                        }
                        if evaluations >= budget.max_expansions {
                            // The optimizer will replay the tentative retained
                            // combination within its own evaluation budget.
                            search_work_limit_hit = true;
                            return Ok(truncated);
                        }
                        evaluations += 1;
                        let signed = funds.is_some() && uses_singleton_signed_execution(&candidate.edges);
                        let input = match probe_path(&candidate.edges, &Amount(amount.clone()), signed) {
                            Ok(quote) => Some(quote.amount_in.0),
                            Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                                split_rate_budget.limited = true;
                                return Ok(truncated);
                            }
                            Err(_) => None,
                        };
                        let fits = input.as_ref().is_some_and(|input| input <= available);
                        partial_inputs.insert(key, input);
                        Ok(fits)
                    },
                    Some(&mut split_capacity_termination),
                );
                if split_capacity_termination != crate::SplitCapacityTermination::Complete {
                    search_work_limit_hit = true;
                }
                if !matches!(capacity, Ok(None)) {
                    break;
                }
            }
            match capacity {
                Err(error) if error.0 == crate::CAPACITY_REFINEMENT_CUTOFF => refinement_deadline_hit = true,
                Err(error) => return Err(error),
                Ok(Some(cover)) if cover.len() > 1 => {
                    let fits = if let Some((_, limit)) = refinement.filter(|_| !truncated) {
                        let mut total = BigUint::zero();
                        let mut fits = true;
                        for candidate in &candidates {
                            let Some(amount) = cover.get(&candidate.edges) else {
                                continue;
                            };
                            let input = if amount == candidate.output_target() {
                                Some(candidate.amount_in.0.clone())
                            } else if let Some(input) =
                                partial_inputs.get(&(candidate.edges.clone(), amount.0.clone()))
                            {
                                input.clone()
                            } else if capacity_cutoff() {
                                refinement_deadline_hit = true;
                                None
                            } else if evaluations >= budget.max_expansions {
                                search_work_limit_hit = true;
                                None
                            } else {
                                execution.check_deadline()?;
                                evaluations += 1;
                                let signed = funds.is_some() && uses_singleton_signed_execution(&candidate.edges);
                                match split_rate_budget.probe(|| probe_path(&candidate.edges, amount, signed)) {
                                    Ok(quote) => Some(quote.amount_in.0),
                                    Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                                        split_rate_budget.limited = true;
                                        None
                                    }
                                    Err(_) => None,
                                }
                            };
                            let Some(input) = input else {
                                fits = false;
                                break;
                            };
                            total += input;
                            if total > limit.0 {
                                fits = false;
                                break;
                            }
                        }
                        fits
                    } else {
                        true
                    };
                    if fits {
                        retained_cover = cover;
                    }
                }
                Ok(_) => {}
            }
        }
        if !refinement_deadline_hit {
            let (cover, comparisons_limited) = crate::best_disjoint_pair(
                fallback.as_ref().map(|full| (full.edges.as_slice(), &full.amount_in)),
                &retained_cover,
                candidates.iter().map(|candidate| (candidate.edges.as_slice(), candidate.output_target())),
                &state,
                (output, refinement.map(|(_, limit)| limit), split_parts),
                |edges| split_family(edges, funds.is_some(), |id| state.get(id)),
                remaining,
                requires_first,
                |total, best| total < best,
                || {
                    execution.check_deadline()?;
                    Ok(!capacity_cutoff())
                },
                |edges, amount| {
                    execution.check_deadline()?;
                    if capacity_cutoff() {
                        refinement_deadline_hit = true;
                        return Ok(None);
                    }
                    if evaluations >= budget.max_expansions {
                        search_work_limit_hit = true;
                        return Ok(None);
                    }
                    evaluations += 1;
                    let signed = funds.is_some() && uses_singleton_signed_execution(edges);
                    match split_rate_budget.probe(|| probe_path(edges, amount, signed)) {
                        Ok(quote) if quote.amount_out >= *amount => Ok(Some(quote.amount_in)),
                        Err(error) if error.0 == "BUDGET_EXHAUSTED" => Err(error),
                        _ => Ok(None),
                    }
                },
            )?;
            search_work_limit_hit |= comparisons_limited;
            refinement_deadline_hit |= capacity_cutoff();
            if let Some(cover) = cover {
                retained_cover = cover;
                if truncated {
                    candidates.sort_by_key(|candidate| !retained_cover.contains_key(&candidate.edges));
                }
            }
        }
    }
    let direct_slot = crate::reserve_direct_fill(
        &mut candidates,
        remaining,
        fallback.as_ref().map(|full| full.edges.as_slice()),
        &retained_cover,
        |path| &path.edges,
        |path| path.output_target() == output && fundable(path),
        |a, b| ranking.compare(&a.edges, &b.edges).then_with(|| a.amount_in.cmp(&b.amount_in)),
    );
    let priced_slot = ranking.reserve(&mut candidates, remaining, &retained_cover, direct_slot, |path| &path.edges);
    let available = crate::diversity::reserve(
        graph, &execution, &mut candidates, remaining,
        fallback.as_ref().map(|full| full.edges.as_slice()),
        |i, path| [direct_slot, priced_slot].contains(&Some(i)) || retained_cover.contains_key(&path.edges),
        |path| &path.edges, |path| path.output_target() == output && fundable(path),
    )?;
    if split_enabled {
        crate::diversity::reserve_shared(
            &execution, &mut candidates, remaining, available,
            fallback.as_ref().map(|full| full.edges.as_slice()),
            |path| &path.edges, |path| path.output_target() == output && fundable(path),
        )?;
    }
    candidates.truncate(remaining);
    if let Some(full) = fallback {
        let rank = fallback_rank.map_or(candidates.len(), |rank| rank.min(candidates.len()));
        candidates.insert(rank, full);
    }
    for candidate in &mut candidates {
        candidate.split_seed_output = retained_cover.remove(&candidate.edges);
    }
    execution.check_deadline()?;
    let mut candidates = misses.finish(candidates, |q| &q.edges, &continuation_check,
        budget, &mut expansions, &mut search_work_limit_hit)?;
    let priced_seed = ranking.best_retained(candidates.iter().map(|path| {
        (path.output_target() == output && fundable(path)).then_some(path.edges.as_slice())
    }));
    let missing_direct_state = missing_direct_state.filter(|_| {
        !conflicting_pair && candidates.is_empty() && missing_edges == graph.incoming_edges(buy).len()
    });
    let search_work_limit_hit = search_work_limit_hit || repricing_limit_hit.get();
    let supplement = crate::supplement::Request {
        graph, state: &state, excluded: &excluded, execution: &execution,
        start: buy, target: sell, reverse: true, amount: output,
        hops: budget.max_hops, cutoff: refinement.map(|(limits, _)| limits.cutoff),
        truncated: search_work_limit_hit
            || pool_limit_hit
            || dropped_labels > 0
            || candidate_limit_dropped > 0
            || refinement_deadline_hit,
    }.append(
        &mut candidates, |q| &q.edges,
        |q| (q.output_target() == output && fundable(q)).then_some(&q.amount_in),
        |edges| probe_path(edges, output, funds.is_some() && uses_singleton_signed_execution(edges)),
    )?;
    if empty_truncated && candidates.is_empty() {
        return Err(err("BUDGET_EXHAUSTED"));
    }
    Ok(ExactOutSearchResult {
        supplement,
        // Missing funded pair state is excluded before probing. Its absence
        // still makes a tick-only explanation of the failed request unsafe.
        insufficient_tick_data: missing_edges == 0 && ticks.insufficient(),
        priced_seed,
        fee_probe_path_limit_hit: ranking.path_limit_hit,
        fee_probe_deadline_hit: ranking.deadline_hit,
        missing_direct_state,
        candidate_limit_dropped,
        search_work_limit_hit,
        pool_limit_hit,
        traversal_limit_hit: split_rate_budget.limited,
        traversal: None,
        candidates,
        excluded_pools: excluded,
        budget_exhausted: exhausted
            || search_work_limit_hit
            || pool_limit_hit
            || dropped_labels > 0
            || refinement_deadline_hit,
        refinement_deadline_hit,
        expansions,
        evaluations,
        max_labels_per_token: label_limit,
        dropped_labels,
    })
}

pub(super) fn quote_edge(
    pool: &Pool,
    edge: &Edge,
    target: &Amount,
    funds: Option<Funds<'_>>,
) -> Result<(xone_protocol_math::exact_out::ExactOutSwap, bool)> {
    if pool.multi_asset.is_some() {
        let (from, to) = edge_tokens(pool, edge)?;
        let q = if xone_protocol_math::managed_v2_pool::supports_bpt_exact_out(&pool.protocol)
            && (from == pool.pool_id || to == pool.pool_id)
        {
            let funds = funds.ok_or_else(|| err("MANAGED_V2_BPT_FUNDS_REQUIRED"))?;
            xone_protocol_math::managed_v2_pool::quote_bpt_exact_out(
                pool,
                target,
                from,
                to,
                funds.sender,
                funds.recipient,
            )?
        } else {
            xone_protocol_math::multi_asset::quote_exact_out_tokens(pool, target, from, to)?
        };
        Ok((xone_protocol_math::exact_out::ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        }, false))
    } else if let Some(slipstream) = &pool.slipstream_context {
        let origin = funds.map_or(slipstream.view_origin.as_str(), |funds| funds.sender);
        xone_protocol_math::exact_out::quote_exact_out_for_origin(
            pool,
            target,
            edge.zero_for_one,
            origin,
        ).map(|quote| (quote, false))
    } else {
        xone_protocol_math::exact_out::quote_exact_out_with_mode(pool, target, edge.zero_for_one)
    }
}
