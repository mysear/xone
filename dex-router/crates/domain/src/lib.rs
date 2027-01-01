use num_bigint::BigUint;
use num_traits::Zero;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fmt, ops::{Deref, DerefMut}, str::FromStr, sync::Arc};

pub fn valid_route_search_budget(
    max_hops: usize,
    max_candidates: usize,
    max_expansions: usize,
    split_parts: usize,
) -> bool {
    (1..=4).contains(&max_hops)
        && (1..=256).contains(&max_candidates)
        && (1..=100_000).contains(&max_expansions)
        && (1..=100).contains(&split_parts)
}

/// Validate dependencies that can be mutated across physical pool identities.
pub fn validate_pool_dependencies<'a>(pools: impl IntoIterator<Item = &'a Pool>) -> Result<()> {
    let rows = pools.into_iter().collect::<Vec<_>>();
    pancake_dependencies::validate(rows.iter().copied())?;
    slipstream_dependencies::validate(rows.iter().copied())?;
    managed_v2_dependencies::validate(rows.iter().copied())?;
    curve_meta_state::validate_meta_dependencies(rows.iter().copied())?;
    curve_crypto_state::validate_crypto_dependencies(rows.iter().copied())?;
    meteora::validate_dependencies(rows.iter().copied())?;
    spl_token_2022::validate_pool_banks(&rows)?;
    pump::validate_dependencies(rows.iter().copied())?;
    raydium::validate_dependencies(rows.iter().copied())?;
    orca::validate_dependencies(rows.iter().copied())?;
    infinity_bin::validate_dependencies(rows.iter().copied())?;
    trident::validate_dependencies(rows.iter().copied())
}

/// Keys for mutable cross-pool state touched by a swap.
///
/// Managed V2 shares the Vault wallet, clock and CASH accounting. Trident
/// shares BentoBox token balances, Infinity Bin shares manager currency
/// reserves and fees, Curve Meta shares its base-pool observation, and Pump
/// validates equal Solana account snapshots. These are the fields that can be
/// changed by a swap and therefore need a scope key.
///
/// V2 and V3 reserves, fee state, and oracle observations are local to the
/// selected pool. Curve Crypto observations and Meteora bins are local in the
/// quote model. SPL-bank balances, Raydium observations, and Orca tick or
/// reward state are local as well. Pancake LM, Pancake BSC LM, Slipstream, and
/// LFJ only compare their own execution-account identities. Those accounts are
/// checked by the prepared full-bank funds scan and swaps do not update a
/// second pool's identity field, so they do not receive a shared key.
/// Pump remains conservative because fixtures do not identify instruction
/// write sets precisely, so every account in its equality check is indexed.
pub fn shared_dependency_keys(pool: &Pool) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(multi) = &pool.multi_asset {
        // Managed V2 and mixed adapters share Vault wallet, clock and CASH.
        if !multi.vault.is_empty() {
            keys.push(format!("managed:{}:{}", pool.chain_key, multi.vault));
        }
    }
    if let Some(state) = &pool.trident_constant_product {
        // BentoBox base, elastic, liquid balance and share accounting is
        // currency-scoped. Pool-local reserves are deliberately not keyed.
        for token in [&pool.token0, &pool.token1] {
            keys.push(format!(
                "trident:{}:{}:{}",
                pool.chain_key,
                state.bento_box.address,
                token,
            ));
        }
    }
    if let Some(state) = &pool.infinity_bin {
        // Bin reserves and protocol fees propagate by manager and currency.
        for token in [&pool.token0, &pool.token1] {
            keys.push(format!(
                "infinity:{}:{}:{}",
                pool.chain_key,
                state.manager,
                token,
            ));
        }
    }
    if let Some(state) = pool
        .multi_asset
        .as_ref()
        .and_then(|state| state.curve_meta.as_ref())
    {
        // Meta swaps propagate the base-pool observation to later pools.
        keys.push(format!(
            "curve-meta:{}:{}",
            pool.chain_key,
            state.base_pool,
        ));
    }
    if let Some(state) = &pool.pump {
        // Pump validates complete account sets by address. The fixture does
        // not expose write sets, so every equal account remains in scope.
        keys.extend(state.accounts.iter().map(|account| {
            format!("pump:{}:{}", pool.chain_key, account.address)
        }));
        keys.extend(
            [
                state.user.as_str(),
                state.vault.as_str(),
                state.creator_vault.as_str(),
                state.fee_recipient.as_str(),
                state.buyback_recipient.as_str(),
            ]
            .into_iter()
            .map(|address| format!("pump:{}:{}", pool.chain_key, address)),
        );
    }
    keys
}

pub mod curve_crypto_state;
pub mod curve_meta_state;
pub mod curve_ng_state;
pub mod facts;
mod formats;
mod swap_transition;
pub mod infinity_bin;
pub mod trident;
pub mod lfj;
pub mod managed_fee_state;
pub mod meteora;
pub mod meteora_token2022;
pub mod pancake_bsc_lm;
mod pancake_dependencies;
pub mod pancake_lm;
pub mod pump;
pub mod pump_amm;
pub mod slipstream_context;
mod slipstream_dependencies;
mod solana_pool_accounts;

/// Policy for the pool's declared token behavior only. Protocol-specific
/// checks still apply, including independently modeled Token-2022 extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum TokenCapability {
    Allowed,
    SimulationOnly,
    Blocked,
    Unknown,
}

/// Known unavailable pool IDs for candidate selection; the source bank stays complete.
pub fn unavailable_pool_reasons<'a>(
    pools: impl IntoIterator<Item = &'a Pool>,
) -> Result<std::collections::BTreeMap<String, String>> {
    let pools = pools.into_iter().collect::<Vec<_>>();
    let mut blocked = managed_v2_dependencies::blocked_pools(pools.iter().copied())?;
    blocked.extend(pump::blocked_pools(pools.iter().copied())?);
    blocked.extend(solana_pool_accounts::blocked_pools(pools.iter().copied()));
    for pool in pools {
        if let Some(m) = pool
            .pump
            .as_ref()
            .filter(|_| pump::supports_curve_profile(&pool.protocol))
        {
            let d = m.data(&pool.pool_id, 166)?;
            if d[48] != 0 {
                blocked.insert(pool.pool_id.clone(), "PUMP_CURVE_COMPLETE".into());
            }
        }
        let reason =
            if protocols::protocol(&pool.protocol).is_none() && pool.protocol != "fixture-cpmm" {
                Some("PROTOCOL_MATH_UNSUPPORTED")
            } else if pool.token_capability() != TokenCapability::Allowed {
                Some("TOKEN_BEHAVIOR_UNSUPPORTED")
            } else {
                None
            };
        if let Some(reason) = reason {
            // Preserve a stronger shared-physical-state exclusion when present.
            blocked
                .entry(pool.pool_id.clone())
                .or_insert_with(|| reason.into());
        }
    }
    Ok(blocked)
}

pub mod managed_v2_bpt_state;
pub mod managed_v2_circuit_state;
pub mod managed_v2_dependencies;
pub mod managed_v2_schedule;
pub mod managed_v2_state;
pub mod multi_asset;
pub mod native_valuation;
pub mod orca;
pub mod orca_adaptive_state;
pub mod orca_math;
pub mod orca_token_2022;
mod pool_encoding;
pub use pool_encoding::PoolEncoding;
pub mod protocols;
pub mod rayclmm_math;
pub mod raydium;
pub mod raydium_clmm;
pub mod singleton;
mod singleton_pool;
pub mod spl_token_2022;
pub mod stable;
pub mod v2_swap;
pub mod v3;
pub mod v3_oracle;
pub mod weighted;
pub use xone_proto as wire;
pub const SCHEMA_VERSION: u32 = 1;
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
#[error("{0}")]
pub struct Error(pub String);
pub fn err(code: &str) -> Error {
    Error(code.to_owned())
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Amount(pub BigUint);
impl FromStr for Amount {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        if s.is_empty()
            || s.len() > 78
            || !s.bytes().all(|v| v.is_ascii_digit())
            || (s.len() > 1 && s.starts_with('0'))
        {
            return Err(err("INVALID_AMOUNT"));
        }
        let n = BigUint::from_str(s).map_err(|_| err("INVALID_AMOUNT"))?;
        if n.bits() > 256 {
            return Err(err("AMOUNT_OVERFLOW"));
        }
        Ok(Self(n))
    }
}
impl Amount {
    pub fn from_be_bytes(b: &[u8]) -> Result<Self> {
        if b.len() != 32 {
            return Err(err("UINT256_REQUIRES_32_BE_BYTES"));
        }
        Ok(Self(BigUint::from_bytes_be(b)))
    }
    fn validate_width(&self) -> Result<()> {
        if self.0.bits() > 256 {
            return Err(err("AMOUNT_OVERFLOW"));
        }
        Ok(())
    }
    pub fn to_be_bytes(&self) -> Result<[u8; 32]> {
        self.validate_width()?;
        let mut b = [0; 32];
        let v = self.0.to_bytes_be();
        b[32 - v.len()..].copy_from_slice(&v);
        Ok(b)
    }
    pub fn checked(n: BigUint) -> Result<Self> {
        if n.bits() > 256 {
            Err(err("AMOUNT_OVERFLOW"))
        } else {
            Ok(Self(n))
        }
    }
    pub fn zero() -> Self {
        Self(BigUint::zero())
    }
}
impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
impl Serialize for Amount {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        if self.0.bits() > 256 {
            return Err(serde::ser::Error::custom("AMOUNT_OVERFLOW"));
        }
        s.serialize_str(&self.to_string())
    }
}
impl<'de> Deserialize<'de> for Amount {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}
pub fn hash<T: Serialize>(v: &T) -> Result<String> {
    hash_and_json_len(v).map(|(digest, _)| digest)
}

/// Canonical digest and compact JSON length of the normalized value, before
/// the cross-language escaping used only for the digest.
pub fn hash_and_json_len<T: Serialize>(v: &T) -> Result<(String, usize)> {
    let value = serde_json::to_value(v).map_err(|_| err("HASH_ENCODING"))?;
    let b = serde_json::to_vec(&value).map_err(|_| err("HASH_ENCODING"))?;
    let json_len = b.len();
    let canonical = escape_json(std::str::from_utf8(&b).map_err(|_| err("HASH_ENCODING"))?);
    Ok((hex::encode(Sha256::digest(canonical.as_bytes())), json_len))
}

fn escape_json(json: &str) -> String {
    json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}
pub fn validate_chain(s: &str) -> Result<()> {
    let (family, id) = s.split_once(':').ok_or_else(|| err("INVALID_CHAIN_KEY"))?;
    let good = match family {
        "evm" => !id.starts_with('0') && !id.is_empty() && id.bytes().all(|v| v.is_ascii_digit()),
        "solana" => {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|v| v.is_ascii_alphanumeric() || v == b'-' || v == b'_')
        }
        _ => false,
    };
    if good {
        Ok(())
    } else {
        Err(err("INVALID_CHAIN_KEY"))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BlockRef {
    pub chain_key: String,
    pub number_or_slot: u64,
    pub hash: String,
    pub parent_hash: String,
    pub timestamp_ms: u64,
}

impl BlockRef {
    pub fn extends(&self, previous: &Self) -> bool {
        let consecutive = self
            .number_or_slot
            .checked_sub(previous.number_or_slot)
            .is_some_and(|delta| {
                if self.chain_key.starts_with("solana:") {
                    delta >= 1
                } else {
                    delta == 1
                }
            });
        self.chain_key == previous.chain_key
            && consecutive
            && self.parent_hash == previous.hash
            && self.timestamp_ms >= previous.timestamp_ms
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRef {
    pub block: BlockRef,
    pub canonical_epoch: u64,
    pub journal_seq: u64,
    pub schema_version: u32,
    pub adapter_set_hash: String,
    pub online_generation: u64,
    pub scope_hash: String,
    pub writer_epoch: u64,
    pub owner_service: String,
    pub owner_assignment_version: u64,
}
/// A pool snapshot shared across immutable views. The first write through
/// a cloned handle detaches the pool data. Shared protocol buffers detach
/// separately when written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pool(Arc<PoolData>);

impl From<PoolData> for Pool {
    fn from(data: PoolData) -> Self {
        Self(Arc::new(data))
    }
}

impl Deref for Pool {
    type Target = PoolData;

    fn deref(&self) -> &PoolData {
        &self.0
    }
}

impl DerefMut for Pool {
    fn deref_mut(&mut self) -> &mut PoolData {
        Arc::make_mut(&mut self.0)
    }
}

impl Serialize for Pool {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.as_ref().serialize(s)
    }
}

impl<'de> Deserialize<'de> for Pool {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        PoolData::deserialize(d).map(Self::from)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename = "Pool", deny_unknown_fields)]
pub struct PoolData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trident_constant_product: Option<trident::TridentState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pancake_lm: Option<pancake_lm::PancakeLmState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pancake_bsc_lm: Option<pancake_bsc_lm::PancakeBscLmState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slipstream_context: Option<slipstream_context::SlipstreamState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfj: Option<lfj::LfjState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meteora: Option<meteora::MeteoraState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pump: Option<pump::PumpState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infinity_bin: Option<infinity_bin::InfinityBinState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singleton_advanced: Option<singleton::SingletonAdvancedState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_asset: Option<multi_asset::MultiAssetState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weighted: Option<weighted::WeightedState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raydium_clmm: Option<raydium_clmm::RaydiumCLMMState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orca_whirlpool: Option<orca::OrcaWhirlpoolState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raydium_cpmm: Option<raydium::RaydiumCPMMState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singleton_cl: Option<singleton::SingletonCLState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stable: Option<stable::StableState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v2: Option<protocols::V2State>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v3: Option<v3::V3State>,
    pub chain_key: String,
    pub pool_id: String,
    pub protocol: String,
    pub token0: String,
    pub token1: String,
    pub reserve0: Amount,
    pub reserve1: Amount,
    pub fee_numerator: u64,
    pub fee_denominator: u64,
    pub adapter_version: String,
    pub token_behavior: String,
}
impl Pool {
    /// A simulation-only classification requires actual execution context
    /// and balance deltas. It never admits the pool to ordinary route math.
    pub fn token_capability(&self) -> TokenCapability {
        match self.token_behavior.as_str() {
            "standard" => TokenCapability::Allowed,
            "simulation-only" | "fee-on-transfer" | "tax" | "transfer-fee" | "rebase"
            | "rebasing" => TokenCapability::SimulationOnly,
            "blocked" | "paused" | "blacklisted" => TokenCapability::Blocked,
            _ => TokenCapability::Unknown,
        }
    }

    pub fn into_data(self) -> PoolData {
        Arc::unwrap_or_clone(self.0)
    }

    pub fn shares_storage(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Allocation identity for counting live snapshots. Addresses may be
    /// reused after release. A weak-reader ledger must retire expired entries
    /// before comparing against a newly pinned snapshot. Never persist this ID.
    pub fn storage_id(&self) -> *const PoolData {
        Arc::as_ptr(&self.0)
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_v2_complete()?;
        if [
            self.singleton_advanced.is_some(),
            self.multi_asset.is_some(),
            self.weighted.is_some(),
            self.stable.is_some(),
            self.v2.is_some(),
            self.v3.is_some(),
            self.singleton_cl.is_some(),
            self.raydium_cpmm.is_some(),
            self.infinity_bin.is_some(),
            self.trident_constant_product.is_some(),
            self.lfj.is_some(),
            self.meteora.is_some(),
            self.pump.is_some(),
            self.pancake_lm.is_some(),
            self.pancake_bsc_lm.is_some(),
            self.slipstream_context.is_some(),
            self.orca_whirlpool.is_some(),
            self.raydium_clmm.is_some(),
        ]
        .into_iter()
        .filter(|v| *v)
        .count()
            > 1
        {
            return Err(err("POOL_MODEL_AMBIGUOUS"));
        }

        if self.protocol == pancake_bsc_lm::PROFILE {
            return self
                .pancake_bsc_lm
                .as_ref()
                .ok_or_else(|| err("BSC4_STATE_REQUIRED"))?
                .validate_pool(self);
        }
        if self.pancake_bsc_lm.is_some() {
            return Err(err("BSC4_PROTOCOL_MISMATCH"));
        }
        if self.protocol == pancake_lm::PROFILE {
            return self
                .pancake_lm
                .as_ref()
                .ok_or_else(|| err("PANCAKE_LM_CONTEXT_REQUIRED"))?
                .validate_pool(self);
        }
        if self.pancake_lm.is_some() {
            return Err(err("PANCAKE_LM_PROTOCOL_MISMATCH"));
        }
        if self.protocol == slipstream_context::PROFILE {
            return self
                .slipstream_context
                .as_ref()
                .ok_or_else(|| err("SLIPSTREAM_CONTEXT_REQUIRED"))?
                .validate_pool(self);
        }
        if self.slipstream_context.is_some() {
            return Err(err("SLIPSTREAM_CONTEXT_PROTOCOL_MISMATCH"));
        }
        if matches!(
            self.protocol.as_str(),
            pump::PROFILE | pump::MIGRATION_PROFILE | pump_amm::PROFILE | pump_amm::BOOST_PROFILE
        ) {
            return self
                .pump
                .as_ref()
                .ok_or_else(|| err("PUMP_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.pump.is_some() {
            return Err(err("PUMP_PROTOCOL_MISMATCH"));
        }
        if meteora::supports_profile(&self.protocol) {
            return self
                .meteora
                .as_ref()
                .ok_or_else(|| err("METEORA_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.meteora.is_some() {
            return Err(err("METEORA_PROTOCOL_MISMATCH"));
        }
        if self.protocol == lfj::PROFILE {
            return self
                .lfj
                .as_ref()
                .ok_or_else(|| err("LFJ_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.lfj.is_some() {
            return Err(err("LFJ_PROTOCOL_MISMATCH"));
        }
        if protocols::protocol(&self.protocol).is_some_and(|p| p.family == "singleton-advanced") {
            return self.validate_singleton_advanced();
        }
        if self.singleton_advanced.is_some() {
            return Err(err("SINGLETON_ADVANCED_PROTOCOL_MISMATCH"));
        }
        if crate::protocols::protocol(&self.protocol).is_some_and(|p| p.family == "multi") {
            return self.validate_multi_asset();
        }
        if self.multi_asset.is_some() {
            return Err(err("MULTI_ASSET_PROTOCOL_MISMATCH"));
        }
        if self.protocol == "balancer-v2-weighted2-equal"
            || self.protocol == "balancer-v2-weighted2-static"
        {
            return self.validate_weighted();
        }
        if self.weighted.is_some() {
            return Err(err("WEIGHTED_PROTOCOL_MISMATCH"));
        }
        if self.protocol == trident::PROFILE {
            return self
                .trident_constant_product
                .as_ref()
                .ok_or_else(|| err("TRIDENT_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.trident_constant_product.is_some() {
            return Err(err("TRIDENT_PROTOCOL_MISMATCH"));
        }
        if self.protocol == infinity_bin::PROFILE {
            return self
                .infinity_bin
                .as_ref()
                .ok_or_else(|| err("INFINITY_BIN_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.infinity_bin.is_some() {
            return Err(err("INFINITY_BIN_PROFILE_MISMATCH"));
        }
        if raydium_clmm::supports_classic_profile(&self.protocol) {
            return self
                .raydium_clmm
                .as_ref()
                .ok_or_else(|| err("RAYCLMM_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.raydium_clmm.is_some() {
            return Err(err("RAYCLMM_PROTOCOL_MISMATCH"));
        }
        if matches!(
            self.protocol.as_str(),
            "orca-whirlpools-static"
                | "orca-whirlpools-rewards"
                | "orca-whirlpools-adaptive"
                | "orca-whirlpools-adaptive-rewards"
                | "orca-whirlpools-adaptive-dynamic"
                | crate::orca_token_2022::PROFILE
        ) {
            return self
                .orca_whirlpool
                .as_ref()
                .ok_or_else(|| err("ORCA_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.orca_whirlpool.is_some() {
            return Err(err("ORCA_PROTOCOL_MISMATCH"));
        }
        if raydium::adapter(&self.protocol).is_some() {
            return self
                .raydium_cpmm
                .as_ref()
                .ok_or_else(|| err("RAYDIUM_STATE_REQUIRED"))?
                .validate(self);
        }
        if self.raydium_cpmm.is_some() {
            return Err(err("RAYDIUM_PROTOCOL_MISMATCH"));
        }

        if let Some(profile) = protocols::protocol(&self.protocol) {
            if profile.family != "singleton"
                && (profile.require_identity
                    || self.v2.is_some()
                    || formats::has_hex_prefix(&self.pool_id))
            {
                protocols::validate_address(&self.pool_id)?;
            }
            if !self.chain_key.starts_with("evm:") {
                return Err(err("PROTOCOL_CHAIN_FAMILY_MISMATCH"));
            }
            if self.adapter_version != profile.adapter {
                return Err(err("ADAPTER_VERSION_MISMATCH"));
            }
            if profile.family == "singleton" {
                let s = self
                    .singleton_cl
                    .as_ref()
                    .ok_or_else(|| err("SINGLETON_STATE_REQUIRED"))?;
                if self.v2.is_some()
                    || self.v3.is_some()
                    || self.stable.is_some()
                    || self.reserve0 != Amount::zero()
                    || self.reserve1 != Amount::zero()
                    || self.fee_denominator != 1000000
                    || self.fee_numerator != u64::from(s.lp_fee)
                {
                    return Err(err("SINGLETON_STATE_REQUIRED"));
                }
                s.validate(&self.protocol, &self.token0, &self.token1)?;
                if !formats::physical_id(&self.pool_id, &s.manager, &s.pool_id) {
                    return Err(err("SINGLETON_PHYSICAL_ID"));
                }
            } else if self.singleton_cl.is_some() {
                return Err(err("SINGLETON_PROTOCOL_MISMATCH"));
            } else if ["aero", "curve", "balancer"].contains(&profile.family) {
                if self.v2.is_some()
                    || self.v3.is_some()
                    || self.fee_denominator != profile.fee_denominator
                {
                    return Err(err("STABLE_STATE_REQUIRED"));
                }
                self.stable
                    .as_ref()
                    .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?
                    .validate(profile.family)?;
                if profile.family == "curve" && !(4000000..=100000000).contains(&self.fee_numerator)
                {
                    return Err(err("CURVE_FEE_RANGE"));
                }
                if profile.family == "balancer"
                    && !(1000000000000..=100000000000000000).contains(&self.fee_numerator)
                {
                    return Err(err("BALANCER_FEE_RANGE"));
                }
                if profile.family == "aero" && self.fee_numerator > 300 {
                    return Err(err("AERO_FEE_RANGE"));
                }
            } else if self.stable.is_some() {
                return Err(err("STABLE_PROTOCOL_MISMATCH"));
            } else if profile.family == "v3" {
                if self.v2.is_some()
                    || !self.reserve0.0.is_zero()
                    || !self.reserve1.0.is_zero()
                    || self.fee_denominator != 1000000
                {
                    return Err(err("V3_STATE_REQUIRED"));
                }
                let v = self.v3.as_ref().ok_or_else(|| err("V3_STATE_REQUIRED"))?;
                v.validate()?;
                v.validate_post_swap_scope(&self.protocol, &self.chain_key)?;
                if self.protocol == "aerodrome-slipstream" {
                    protocols::validate_identity(&v.factory, &v.factory_code_sha256)?;
                    if v.fee_protocol != 0 || self.fee_numerator > 100000 {
                        return Err(err("SLIPSTREAM_STATE_IDENTITY"));
                    }
                }
                if profile.fee_protocol_bits == 8 && v.fee_protocol > 255 {
                    return Err(err("V3_FEE_PROTOCOL_WIDTH"));
                }
                if self.protocol == "pancake-v3"
                    && (v.fee_protocol & 65535 > 10000 || v.fee_protocol >> 16 > 10000)
                {
                    return Err(err("V3_PROTOCOL_FEE_RANGE"));
                }
            } else {
                if self.v3.is_some() {
                    return Err(err("V3_PROTOCOL_MISMATCH"));
                }
                if profile.require_identity && self.v2.is_none() {
                    return Err(err("V2_IDENTITY_REQUIRED"));
                }
                if let Some(v) = &self.v2 {
                    protocols::validate_identity(&v.factory, &v.code_sha256)?;
                }
                if profile.fee_denominator != 0
                    && (self.fee_numerator != profile.fee_numerator
                        || self.fee_denominator != profile.fee_denominator)
                {
                    return Err(err("PROTOCOL_FEE_MISMATCH"));
                }
            }
        } else if self.v2.is_some()
            || self.v3.is_some()
            || self.stable.is_some()
            || self.singleton_cl.is_some()
        {
            return Err(err("PROTOCOL_STATE_MISMATCH"));
        }
        validate_chain(&self.chain_key)?;
        if self.pool_id.is_empty()
            || self.token0.is_empty()
            || self.token1.is_empty()
            || self.token0 == self.token1
            || self.adapter_version.is_empty()
        {
            return Err(err("INVALID_POOL_IDENTITY"));
        }
        if self.fee_denominator == 0 || self.fee_numerator >= self.fee_denominator {
            return Err(err("INVALID_FEE"));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Gap {
    pub from: u64,
    pub to: u64,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HistoryGapArchiveRef {
    pub through: u64,
    pub sha256: String,
}
impl HistoryGapArchiveRef {
    pub fn validate(&self, chain_key: &str) -> Result<()> {
        if !chain_key.starts_with("solana:")
            || self.through == 0
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(err("INVALID_HISTORY_GAP_ARCHIVE_REF"));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub reference: SnapshotRef,
    pub pools: Vec<Pool>,
    pub source: String,
    pub history_gaps: Vec<Gap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_gap_archive: Option<HistoryGapArchiveRef>,
}
pub fn scope_hash(pools: &[Pool]) -> Result<String> {
    let mut ids = pools.iter().map(|p| &p.pool_id).collect::<Vec<_>>();
    ids.sort();
    hash(&ids)
}

/// Proof that every row and all dependencies were checked together. The
/// private owner pins the exact vector and every Pool against in-place writes.
#[derive(Clone, Debug)]
pub struct ValidatedScope(Arc<Vec<Pool>>);

impl ValidatedScope {
    pub fn pools(&self) -> &Arc<Vec<Pool>> {
        &self.0
    }
}

impl Snapshot {
    pub fn validate(&self, owner: &str, assignment: u64) -> Result<()> {
        if let Some(archive) = &self.history_gap_archive {
            archive.validate(&self.reference.block.chain_key)?;
        }
        Self::validate_scope(&self.reference, &self.pools, owner, assignment)
    }

    /// Validate the complete pool scope of a snapshot or an online journal record.
    pub fn validate_scope(
        r: &SnapshotRef,
        pools: &[Pool],
        owner: &str,
        assignment: u64,
    ) -> Result<()> {
        Self::check_scope(r, pools, owner, assignment, &mut Pool::validate)
    }

    /// Validate without modifying the wire input used for hashes and conflict
    /// checks. Only the row-local validation can carry over from another bank.
    pub fn validated_scope(
        r: &SnapshotRef,
        pools: &[Pool],
        owner: &str,
        assignment: u64,
        previous: Option<&ValidatedScope>,
    ) -> Result<ValidatedScope> {
        let mut checked = Vec::with_capacity(pools.len());
        let mut same = previous.is_some_and(|old| old.0.len() == pools.len());
        let mut by_id = None;
        Self::check_scope(r, pools, owner, assignment, &mut |pool| {
            let prior = previous.and_then(|old| {
                if let Some(p) = old.0.get(checked.len()).filter(|p| p.pool_id == pool.pool_id) {
                    return Some(p);
                }
                same = false;
                by_id.get_or_insert_with(|| {
                    old.0.iter().map(|p| (p.pool_id.as_str(), p))
                        .collect::<std::collections::HashMap<_, _>>()
                }).get(pool.pool_id.as_str()).copied()
            });
            if let Some(p) = prior.filter(|p| *p == pool) {
                checked.push(p.clone());
            } else {
                pool.validate()?;
                checked.push(pool.clone());
                same = false;
            }
            Ok(())
        })?;
        if let Some(old) = previous.filter(|_| same) {
            return Ok(old.clone());
        }
        Ok(ValidatedScope(Arc::new(checked)))
    }

    fn check_scope(
        r: &SnapshotRef,
        pools: &[Pool],
        owner: &str,
        assignment: u64,
        validate_row: &mut dyn FnMut(&Pool) -> Result<()>,
    ) -> Result<()> {
        if pools.is_empty() {
            return Err(err("EMPTY_POOL_SCOPE"));
        }
        if r.schema_version != SCHEMA_VERSION {
            return Err(err("UNKNOWN_SCHEMA"));
        }
        if r.owner_service != owner || r.owner_assignment_version != assignment {
            return Err(err("OWNER_MISMATCH"));
        }
        validate_chain(&r.block.chain_key)?;
        if r.writer_epoch == 0
            || r.canonical_epoch == 0
            || r.online_generation == 0
            || r.journal_seq == 0
            || r.block.hash.is_empty()
            || r.adapter_set_hash.is_empty()
        {
            return Err(err("INVALID_SNAPSHOT"));
        }
        let mut seen = BTreeSet::new();
        validate_pool_dependencies(pools.iter())?;
        for p in pools {
            if let Some(stamp) = p
                .multi_asset
                .as_ref()
                .and_then(|s| s.composable_v6.as_ref())
                .and_then(|v| v.rate_snapshot_timestamp)
            {
                if stamp.checked_mul(1000) != Some(r.block.timestamp_ms) {
                    return Err(err("COMPOSABLE_V6_RATE_SNAPSHOT_CLOCK"));
                }
            }
            if let Some(v) = p.v2.as_ref().and_then(|v| v.swap.as_ref()) {
                if v.bank_block_number != r.block.number_or_slot
                    || v.bank_block_hash != r.block.hash
                    || v.bank_unix_timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("V2_SWAP_SNAPSHOT_BANK"));
                }
            }
            if let Some(oracle) = p.v3.as_ref().and_then(|v| v.oracle.as_ref()) {
                if oracle.bank_unix_timestamp.checked_mul(1000) != Some(r.block.timestamp_ms) {
                    return Err(err("V3_ORACLE_SNAPSHOT_BANK"));
                }
            }
            if let Some(s) = &p.pancake_bsc_lm {
                if s.ledger.derived
                    || s.ledger.block_hash != r.block.hash
                    || s.ledger.block_number != r.block.number_or_slot
                    || s.ledger.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("BSC4_CANONICAL_BANK"));
                }
            }
            if let Some(s) = &p.pancake_lm {
                if s.derived {
                    return Err(err("PANCAKE_LM_DERIVED_STATE_NOT_CANONICAL"));
                }
                if s.block_hash != r.block.hash
                    || s.block_number != r.block.number_or_slot
                    || s.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("PANCAKE_LM_SNAPSHOT_BANK"));
                }
            }
            if let Some(s) = &p.slipstream_context {
                if s.derived {
                    return Err(err("SLIPSTREAM_DERIVED_STATE_NOT_CANONICAL"));
                }
                if s.block_hash != r.block.hash
                    || s.block_number != r.block.number_or_slot
                    || s.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("SLIPSTREAM_CONTEXT_SNAPSHOT_BANK"));
                }
            }
            if let Some(m) = &p.pump {
                if m.derived
                    || m.slot != r.block.number_or_slot
                    || m.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("PUMP_SNAPSHOT_BANK"));
                }
            }
            if let Some(m) = &p.meteora {
                if m.derived
                    || m.slot != r.block.number_or_slot
                    || m.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("METEORA_SNAPSHOT_BANK"));
                }
            }
            if let Some(l) = &p.lfj {
                if l.block_hash != r.block.hash
                    || l.block_number != r.block.number_or_slot
                    || l.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("LFJ_SNAPSHOT_BANK"));
                }
            }
            if let Some(trident) = &p.trident_constant_product {
                if trident.block_hash != r.block.hash || trident.timestamp_ms != r.block.timestamp_ms {
                    return Err(err("TRIDENT_SNAPSHOT_BANK"));
                }
            }
            if let Some(b) = &p.infinity_bin {
                if b.block_hash != r.block.hash
                    || b.block_number != r.block.number_or_slot
                    || b.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("INFINITY_BIN_SNAPSHOT_BANK"));
                }
            }
            if let Some(c) = p.multi_asset.as_ref().and_then(|s| s.curve_crypto.as_ref()) {
                if c.block_number != r.block.number_or_slot
                    || c.block_hash != r.block.hash
                    || c.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("CURVE_CRYPTO_SNAPSHOT_BANK"));
                }
            }
            if let Some(m) = p.multi_asset.as_ref().and_then(|s| s.curve_meta.as_ref()) {
                if m.block_number != r.block.number_or_slot
                    || m.block_hash != r.block.hash
                    || m.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("CURVE_META_SNAPSHOT_BANK"));
                }
            }

            if let Some(m) = p.multi_asset.as_ref().and_then(|s| s.managed_v2.as_ref()) {
                if m.execution_context.is_some() {
                    return Err(err("MANAGED_V2_DERIVED_STATE_NOT_CANONICAL"));
                }
                if u64::from(m.last_collection_timestamp) > m.timestamp {
                    return Err(err("MANAGED_V2_SNAPSHOT_COLLECTION_CLOCK"));
                }
                if m.token_info
                    .iter()
                    .any(|v| v.last_change_block > r.block.number_or_slot)
                {
                    return Err(err("MANAGED_V2_SNAPSHOT_TOKEN_BANK"));
                };
                if m.block_number != r.block.number_or_slot
                    || m.block_hash != r.block.hash
                    || m.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("MANAGED_V2_SNAPSHOT_BANK"));
                }
            }
            if let Some(m) = p.multi_asset.as_ref().and_then(|s| s.managed_fees.as_ref()) {
                if m.block_number != r.block.number_or_slot
                    || m.block_hash != r.block.hash
                    || m.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("MANAGED_FEE_SNAPSHOT_BANK"));
                }
            }
            if let Some(ng) = p.multi_asset.as_ref().and_then(|s| s.curve_ng.as_ref()) {
                if ng.block_hash != r.block.hash
                    || ng.block_number != r.block.number_or_slot
                    || ng.timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
                {
                    return Err(err("CURVE_NG_SNAPSHOT_BANK"));
                }
            }
            if p.singleton_advanced
                .as_ref()
                .is_some_and(|a| a.snapshot_block_hash != r.block.hash)
            {
                return Err(err("SINGLETON_ADVANCED_SNAPSHOT_BANK"));
            }
            if p.raydium_clmm
                .as_ref()
                .is_some_and(|s| {
                    s.bank_slot != r.block.number_or_slot
                        || s.bank_unix_timestamp != r.block.timestamp_ms / 1000
                })
            {
                return Err(err("RAYCLMM_SNAPSHOT_BANK"));
            }
            if p.orca_whirlpool.as_ref().is_some_and(|o| {
                o.bank_slot != r.block.number_or_slot
                    || o.bank_unix_timestamp != r.block.timestamp_ms / 1000
                    || o.adaptive.is_some()
                        && o.bank_unix_timestamp.checked_mul(1000) != Some(r.block.timestamp_ms)
            }) {
                return Err(err("ORCA_SNAPSHOT_BANK"));
            }
            if p.raydium_cpmm
                .as_ref()
                .is_some_and(|s| {
                    s.bank_slot != r.block.number_or_slot
                        || s.bank_unix_timestamp != r.block.timestamp_ms / 1000
                })
            {
                return Err(err("RAYDIUM_SNAPSHOT_BANK"));
            }
            validate_row(p)?;
            if p.chain_key != r.block.chain_key || !seen.insert(&p.pool_id) {
                return Err(err("POOL_SCOPE_MISMATCH"));
            }
        }
        if scope_hash(pools)? != r.scope_hash {
            return Err(err("SCOPE_HASH_MISMATCH"));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub reference: SnapshotRef,
    pub kind: String,
    pub record_id: String,
    pub payload_hash: String,
    pub pools: Vec<Pool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_facts: Option<facts::FactBatch>,
}
impl Record {
    pub fn validate_payload(&self) -> Result<()> {
        self.check_payload(&hash(&self.pools)?)
    }

    fn check_payload(&self, digest: &str) -> Result<()> {
        if digest != self.payload_hash {
            return Err(err("PAYLOAD_HASH_MISMATCH"));
        }
        self.validate_facts()
    }

    pub fn validate_facts(&self) -> Result<()> {
        if let Some(facts) = &self.normalized_facts {
            facts.validate_scope(&self.kind, &self.reference.block, &self.pools)?;
        }
        Ok(())
    }
}

pub mod wire_conversion;

#[cfg(test)]
mod validated_scope_tests {
    use super::*;

    fn snapshot() -> Snapshot {
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
    }

    fn checked(reference: &SnapshotRef, pools: &[Pool], previous: Option<&ValidatedScope>) -> ValidatedScope {
        Snapshot::validated_scope(reference, pools, "chain-parser-go", 1, previous).unwrap()
    }

    fn scoped(base: &Snapshot, pools: Vec<Pool>) -> (SnapshotRef, Vec<Pool>) {
        let mut reference = base.reference.clone();
        reference.scope_hash = scope_hash(&pools).unwrap();
        (reference, pools)
    }

    #[test]
    fn scope_edits_keep_exact_rows_and_storage() {
        let base = snapshot();
        let first = checked(&base.reference, &base.pools, None);
        let mut cases = vec![base.pools[..base.pools.len() - 1].to_vec(), base.pools[..base.pools.len() - 2].to_vec(), base.pools[1..].to_vec()];
        let mut middle = base.pools.clone();
        middle.remove(1);
        cases.push(middle);
        let mut appended = base.pools.clone();
        let mut added = appended[0].clone();
        added.pool_id = "0x000000000000000000000000000000000000ffff".into();
        added.token0 = "TAIL_A".into();
        added.token1 = "TAIL_B".into();
        appended.push(added);
        cases.push(appended);
        for candidate in cases {
            let (reference, pools) = scoped(&base, candidate);
            let next = checked(&reference, &pools, Some(&first));
            assert_eq!(next.pools().iter().map(|pool| &pool.pool_id).collect::<Vec<_>>(), pools.iter().map(|pool| &pool.pool_id).collect::<Vec<_>>());
            for pool in &pools {
                if let Some(old) = first.pools().iter().find(|old| old.pool_id == pool.pool_id) {
                    assert!(old.shares_storage(pool));
                }
            }
            for old in first.pools().iter() {
                if !pools.iter().any(|pool| pool.pool_id == old.pool_id) {
                    assert!(!next.pools().iter().any(|pool| pool.pool_id == old.pool_id));
                }
            }
        }
    }

    #[test]
    fn tail_deletions_match_fresh_validation() {
        let base = snapshot();
        let template = base.pools[0].clone();
        let mut pools = (0..64)
            .map(|index| {
                let mut pool = template.clone();
                pool.pool_id = format!("0x{index:040x}");
                pool.token0 = format!("TAIL_A{index}");
                pool.token1 = format!("TAIL_B{index}");
                pool
            })
            .collect::<Vec<_>>();
        let (initial_reference, initial_pools) = scoped(&base, pools.clone());
        let mut previous = checked(&initial_reference, &initial_pools, None);
        let mut deletions = 0;
        while pools.len() > 1 {
            pools.pop();
            let (reference, candidate) = scoped(&base, pools.clone());
            let incremental = checked(&reference, &candidate, Some(&previous));
            let fresh = checked(&reference, &candidate, None);
            assert_eq!(incremental.pools().iter().map(|pool| &pool.pool_id).collect::<Vec<_>>(), fresh.pools().iter().map(|pool| &pool.pool_id).collect::<Vec<_>>());
            previous = incremental;
            deletions += 1;
        }
        assert!(deletions >= 30);
    }
}
