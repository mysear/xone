use crate::{err, wire, Amount, BlockRef, Pool, Result, Snapshot};
use num_bigint::{BigInt, Sign};
use num_traits::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod singleton;
use self::singleton::{
    singleton_pool_states, validate_singleton_event, validate_singleton_swap,
    validate_singleton_transitions,
};

fn concentrated_states(pools: &[Pool]) -> BTreeMap<&str, &crate::v3::V3State> {
    pools.iter().filter_map(|pool| {
        pool.concentrated_core().map(|state| (pool.pool_id.as_str(), state))
    }).collect()
}

fn covers_position_tick(state: &crate::v3::V3State, tick: i32) -> bool {
    if state.tick_spacing <= 0 || tick % state.tick_spacing != 0 {
        return false;
    }
    let word = (tick / state.tick_spacing).div_euclid(256);
    state.tick_words.binary_search_by_key(&word, |row| row.word_pos).is_ok()
}

/// Read gross and signed net liquidity for a tick in a covered bitmap word.
pub fn position_tick_amounts(state: &crate::v3::V3State, tick: i32) -> Result<(BigInt, BigInt)> {
    let Ok(index) = state.ticks.binary_search_by_key(&tick, |row| row.tick) else {
        return Ok((BigInt::default(), BigInt::default()));
    };
    let row = &state.ticks[index];
    Ok((
        BigInt::from(row.liquidity_gross.0.clone()),
        BigInt::from(crate::v3::parse_liquidity_net(&row.liquidity_net)?),
    ))
}

/// Apply a Mint or Burn to a tick's (gross, net) liquidity amounts.
pub fn apply_position_tick((gross, net): &mut (BigInt, BigInt), delta: &BigInt, upper: bool) -> bool {
    *gross += delta;
    if upper {
        *net -= delta;
    } else {
        *net += delta;
    }
    gross.sign() != Sign::Minus
        && gross.bits() <= 128
        && net.magnitude() <= gross.magnitude()
        && net.to_i128().is_some()
}

impl Pool {
    pub fn concentrated_core(&self) -> Option<&crate::v3::V3State> {
        self.v3
            .as_ref()
            .or_else(|| self.pancake_bsc_lm.as_ref().map(|state| &state.ledger.core))
            .or_else(|| self.pancake_lm.as_ref().map(|state| &state.core))
            .or_else(|| self.slipstream_context.as_ref().map(|state| &state.core))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SwapFact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infinity_fee: Option<InfinityClFactFee>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concentrated: Option<ConcentratedSwapState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfj_bin_id: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub amount_unit: String,
    pub event_id: String,
    pub tx_hash: String,
    pub tx_index: u64,
    pub log_index: u64,
    pub pool_id: String,
    pub token0: String,
    pub token1: String,
    pub amount0_in: Amount,
    pub amount1_in: Amount,
    pub amount0_out: Amount,
    pub amount1_out: Amount,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConcentratedSwapState {
    pub sqrt_price_x96: Amount,
    pub tick: i32,
    pub liquidity: Amount,
}
impl ConcentratedSwapState {
    fn validate(&self) -> Result<()> {
        use crate::v3::{sqrt_ratio_at_tick, MAX_TICK, MIN_TICK};
        if !(MIN_TICK..MAX_TICK).contains(&self.tick) || self.liquidity.0.bits() > 128 {
            return Err(err("FACT_CL_SWAP_STATE"));
        }
        let upper = sqrt_ratio_at_tick(self.tick + 1)?;
        if self.sqrt_price_x96.0 < sqrt_ratio_at_tick(self.tick)?
            || self.sqrt_price_x96.0 > upper
            || (self.tick + 1 == MAX_TICK && self.sqrt_price_x96.0 == upper)
        {
            return Err(err("FACT_CL_SWAP_STATE"));
        }
        Ok(())
    }

    fn to_proto(&self) -> Result<wire::ConcentratedSwapState> {
        Ok(wire::ConcentratedSwapState {
            sqrt_price_x96: Some(to_amount(&self.sqrt_price_x96)?),
            tick: self.tick,
            liquidity: Some(to_amount(&self.liquidity)?),
        })
    }

    fn from_proto(state: wire::ConcentratedSwapState) -> Result<Self> {
        Ok(Self {
            sqrt_price_x96: from_amount(state.sqrt_price_x96)?,
            tick: state.tick,
            liquidity: from_amount(state.liquidity)?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FactBlock {
    pub block: BlockRef,
    pub swaps: Vec<SwapFact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub liquidity: Vec<LiquidityFact>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConcentratedLiquidityChange {
    pub owner: String,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity: Amount,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LiquidityFact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v4_position: Option<SingletonPositionChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infinity_cl_position: Option<SingletonPositionChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initialization: Option<ConcentratedSwapState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concentrated: Option<ConcentratedLiquidityChange>,
    pub event_id: String,
    pub tx_hash: String,
    pub tx_index: u64,
    pub log_index: u64,
    pub pool_id: String,
    pub token0: String,
    pub token1: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sender: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub recipient: String,
    pub amount0: Amount,
    pub amount1: Amount,
    pub amount_unit: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FactBatch {
    pub schema_version: u32,
    pub decoder_version: String,
    pub blocks: Vec<FactBlock>,
    pub reverted_blocks: Vec<BlockRef>,
}
const SINGLETON_JOURNAL: &str = "+singleton-journal/1";
const FULL_SINGLETON_JOURNAL: &str = "+singleton-journal/2";
const FULL_CL_JOURNAL: &str = "+cl-journal/1";

fn split_singleton_journal(version: &str) -> (&str, u8) {
    if let Some(base) = version.strip_suffix(FULL_SINGLETON_JOURNAL) {
        return (base, 2);
    }
    if let Some(base) = version.strip_suffix(SINGLETON_JOURNAL) {
        return (base, 1);
    }
    (version, 0)
}

fn full_cl_decoder(version: &str) -> Option<&str> {
    let (version, _) = split_singleton_journal(version);
    let decoder = version.strip_suffix(FULL_CL_JOURNAL)?;
    let decoder = decoder.strip_suffix("+pair-liquidity/1").unwrap_or(decoder);
    Some(decoder.strip_suffix("+trident-shares/2")
        .or_else(|| decoder.strip_suffix("+trident-shares/1")).unwrap_or(decoder))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InfinityClFactFee {
    pub total_pips: u32,
    pub protocol_pips: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SingletonPositionChange {
    pub owner: String,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity_delta: String,
    pub salt: String,
}

impl SingletonPositionChange {
    fn to_proto(&self) -> Result<wire::SingletonPositionChange> {
        if !raw_hash(&self.salt) {
            return Err(err("FACT_POSITION_SALT"));
        }
        Ok(wire::SingletonPositionChange {
            owner: self.owner.clone(),
            tick_lower: self.tick_lower,
            tick_upper: self.tick_upper,
            liquidity_delta: self.liquidity_delta.clone(),
            salt: hex::decode(&self.salt[2..]).map_err(|_| err("FACT_POSITION_SALT"))?,
        })
    }

    fn from_proto(value: wire::SingletonPositionChange) -> Result<Self> {
        if value.salt.len() != 32 {
            return Err(err("FACT_POSITION_SALT"));
        }
        Ok(Self {
            owner: value.owner,
            tick_lower: value.tick_lower,
            tick_upper: value.tick_upper,
            liquidity_delta: value.liquidity_delta,
            salt: format!("0x{}", hex::encode(value.salt)),
        })
    }
}

fn raw_hash(s: &str) -> bool {
    s.starts_with("0x")
        && s == s.to_ascii_lowercase()
        && hex::decode(&s[2..]).is_ok_and(|v| v.len() == 32)
}
fn valid_block(b: &BlockRef, chain: &str) -> bool {
    b.chain_key == chain
        && b.chain_key.starts_with("evm:")
        && raw_hash(&b.hash)
        && raw_hash(&b.parent_hash)
        && b.timestamp_ms > 0
}
impl FactBatch {
    /// Replay position boundaries covered by both validated bitmap snapshots.
    /// Complete receipt windows also account for all untouched boundaries.
    pub fn validate_tick_transition(&self, parent: &[Pool], child: &[Pool]) -> Result<()> {
        let mut positions = self.blocks.iter().flat_map(|block| {
            block.liquidity.iter().filter_map(|event| {
                event.concentrated.as_ref().map(|change| (event, change))
            })
        }).peekable();
        let mut initialized = self.blocks.iter().flat_map(|block| {
            block.liquidity.iter().filter(|event| event.initialization.is_some())
        }).peekable();
        let full_cl = full_cl_decoder(&self.decoder_version).is_some();
        if !full_cl && positions.peek().is_none() && initialized.peek().is_none() {
            return Ok(());
        }
        let before = concentrated_states(parent);
        if initialized.any(|event| before.contains_key(event.pool_id.as_str())) {
            return Err(err("FACT_CL_INITIALIZATION_ORDER"));
        }
        let after = concentrated_states(child);
        let mut boundaries = BTreeMap::new();
        for (event, change) in positions {
            let id = event.pool_id.as_str();
            let Some((prior, next)) = before.get(id).zip(after.get(id)) else {
                continue;
            };
            if prior.tick_spacing != next.tick_spacing {
                return Err(err("V3_PARENT_TICK_LIQUIDITY_MISMATCH"));
            }
            let sign = if event.kind == "BURN" { Sign::Minus } else { Sign::Plus };
            let delta = BigInt::from_biguint(sign, change.liquidity.0.clone());
            for (upper, tick) in [(false, change.tick_lower), (true, change.tick_upper)] {
                let liquidity = match boundaries.entry((id, tick)) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        if !covers_position_tick(prior, tick) || !covers_position_tick(next, tick) {
                            continue;
                        }
                        entry.insert(position_tick_amounts(prior, tick)?)
                    }
                };
                if !apply_position_tick(liquidity, &delta, upper) {
                    return Err(err("V3_PARENT_TICK_LIQUIDITY_WIDTH"));
                }
            }
        }
        for (&(id, tick), expected) in &boundaries {
            if &position_tick_amounts(after[id], tick)? != expected {
                return Err(err("V3_PARENT_TICK_LIQUIDITY_MISMATCH"));
            }
        }
        if full_cl {
            for pool in child.iter().filter(|pool| self.complete_cl_covers(pool)) {
                let id = pool.pool_id.as_str();
                let Some((prior, next)) = before.get(id).zip(after.get(id)) else {
                    continue;
                };
                if prior.tick_spacing != next.tick_spacing {
                    return Err(err("V3_PARENT_TICK_LIQUIDITY_MISMATCH"));
                }
                let prior_untouched = prior.ticks.iter().filter(|row| {
                    covers_position_tick(next, row.tick) && !boundaries.contains_key(&(id, row.tick))
                });
                let next_untouched = next.ticks.iter().filter(|row| {
                    covers_position_tick(prior, row.tick) && !boundaries.contains_key(&(id, row.tick))
                });
                if prior_untouched.ne(next_untouched) {
                    return Err(err("V3_PARENT_TICK_LIQUIDITY_MISMATCH"));
                }
            }
        }
        Ok(())
    }

    /// Whether the producer qualified complete concentrated-pool receipts for this pool.
    pub fn complete_cl_covers(&self, pool: &Pool) -> bool {
        if self.blocks.first().is_none_or(|block| block.block.chain_key != pool.chain_key) {
            return false;
        }
        let uniswap = pool.protocol == "uniswap-v3" && pool.v3.is_some();
        match full_cl_decoder(&self.decoder_version) {
            Some("uniswap-v2-v3-swaps/1" | "op-stack-v2-v3-swaps/1" | "arbitrum-sushiswap-v2-swaps/1") => uniswap,
            Some("base-slipstream-swaps/1") => uniswap || match pool.protocol.as_str() {
                "aerodrome-slipstream" => pool.v3.is_some(),
                crate::slipstream_context::PROFILE => pool.slipstream_context.is_some(),
                _ => false,
            },
            Some("bsc-pancake-swaps/1") => match pool.protocol.as_str() {
                "pancake-v3" => pool.v3.is_some(),
                crate::pancake_lm::PROFILE => pool.pancake_lm.is_some(),
                crate::pancake_bsc_lm::PROFILE => pool.pancake_bsc_lm.is_some(),
                _ => false,
            },
            Some("avalanche-settled-swaps/1" | "avalanche-lfj-v21-settled-swaps/1" | "avalanche-lfj-v21-settled-swaps/2") => uniswap,
            _ => false,
        }
    }

    pub fn validate_singleton_parent_transition(&self, parent: &[Pool], child: &[Pool]) -> Result<()> {
        let (_, revision) = split_singleton_journal(&self.decoder_version);
        if revision == 0 {
            return Ok(());
        }
        let snapshots = singleton_pool_states(child, None);
        let mut parents = singleton_pool_states(parent, None);
        parents.retain(|id, _| snapshots.contains_key(id));
        if parents.is_empty() {
            return Ok(());
        }
        validate_singleton_transitions(&self.blocks, &snapshots, &parents, revision >= 2)
    }

    pub fn is_avalanche_settlement(&self) -> bool {
        let version = self.decoder_version.as_str();
        let (version, _) = split_singleton_journal(version);
        let version = version.strip_suffix(FULL_CL_JOURNAL).unwrap_or(version);
        let version = version.strip_suffix("+cl-initialize/1").unwrap_or(version);
        let version = version.strip_suffix("+cl-swap-state/1").unwrap_or(version);
        let version = version.strip_suffix("+cl-liquidity/1").unwrap_or(version);
        matches!(
            version.strip_suffix("+pair-liquidity/1").unwrap_or(version),
            "avalanche-settled-swaps/1"
                | "avalanche-lfj-v21-settled-swaps/1"
                | "avalanche-lfj-v21-settled-swaps/2"
        )
    }
    pub fn validate(&self, kind: &str, snapshot: &Snapshot) -> Result<()> {
        self.validate_scope(kind, &snapshot.reference.block, &snapshot.pools)
    }

    pub(crate) fn validate_scope(&self, kind: &str, tip: &BlockRef, pools: &[Pool]) -> Result<()> {
        let (version, singleton_revision) = split_singleton_journal(&self.decoder_version);
        let full_cl_version = version.strip_suffix(FULL_CL_JOURNAL);
        let full_cl = full_cl_version.is_some();
        let version = full_cl_version.unwrap_or(version);
        let cl_init = version.strip_suffix("+cl-initialize/1");
        let version = cl_init.unwrap_or(version);
        let cl_swap = version.strip_suffix("+cl-swap-state/1");
        let decoder = cl_swap.unwrap_or(version);
        let cl_decoder = decoder.strip_suffix("+cl-liquidity/1");
        let decoder = cl_decoder.unwrap_or(decoder);
        if full_cl && (cl_init.is_some() || cl_swap.is_some() || cl_decoder.is_some()) {
            return Err(err("FACT_SCHEMA_OR_LIMIT"));
        }
        let pair_decoder = decoder.strip_suffix("+pair-liquidity/1");
        let decoder = pair_decoder.unwrap_or(decoder);
        let liquidity_decoder = decoder.strip_suffix("+trident-shares/2");
        let base = liquidity_decoder.or_else(|| decoder.strip_suffix("+trident-shares/1"));
        let trident = base.is_some();
        let version = base.unwrap_or(decoder);
        if trident
            && !pools.iter().any(|pool| {
                pool.protocol == crate::trident::PROFILE && pool.trident_constant_product.is_some()
            })
        {
            return Err(err("FACT_POOL_SCOPE"));
        }
        let native_bnb = version == "evm-v2-swap/2" && tip.chain_key == "evm:56";
        let pancake_v3 = version == "bsc-pancake-swaps/1" && tip.chain_key == "evm:56";
        let native_ethereum = version == "ethereum-uniswap-v2-swap/1" && tip.chain_key == "evm:1";
        let uniswap_v3 = version == "uniswap-v2-v3-swaps/1"
            && matches!(
                tip.chain_key.as_str(),
                "evm:1" | "evm:10" | "evm:137" | "evm:8453" | "evm:42161"
            );
        let op_stack = version == "op-stack-v2-v3-swaps/1"
            && matches!(tip.chain_key.as_str(), "evm:10" | "evm:8453");
        let slipstream = version == "base-slipstream-swaps/1" && tip.chain_key == "evm:8453";
        let sushi = version == "arbitrum-sushiswap-v2-swaps/1" && tip.chain_key == "evm:42161";
        let settlement = self.is_avalanche_settlement() && tip.chain_key == "evm:43114";
        let lfj_bin_facts = version == "avalanche-lfj-v21-settled-swaps/2";
        let lfj = lfj_bin_facts || version == "avalanche-lfj-v21-settled-swaps/1";
        if self.schema_version != 1
            || (version != "uniswap-v2/1"
                && !native_bnb
                && !pancake_v3
                && !native_ethereum
                && !uniswap_v3
                && !op_stack
                && !slipstream
                && !sushi
                && !settlement)
            || self.blocks.len() + self.reverted_blocks.len() > 100000
        {
            return Err(err("FACT_SCHEMA_OR_LIMIT"));
        }
        if !["BLOCK_COMMIT", "REORG_COMMIT"].contains(&kind) {
            return Err(err("FACT_KIND"));
        }
        let valid_count = if settlement {
            (1..=128).contains(&self.blocks.len())
        } else {
            self.blocks.len() == 1
        };
        if kind == "BLOCK_COMMIT" && (!valid_count || !self.reverted_blocks.is_empty()) {
            return Err(err("FACT_BLOCK_REQUIRED"));
        }
        let pancake_scope = |pool: &Pool| {
            pool.protocol == "pancake-v2" && pool.chain_key == "evm:56" && pool.v2.is_some()
        };
        let pancake_v3_scope = |pool: &Pool| {
            pool.chain_key == "evm:56"
                && match pool.protocol.as_str() {
                    "pancake-v3" => pool.v3.is_some(),
                    crate::pancake_lm::PROFILE => pool.pancake_lm.is_some(),
                    crate::pancake_bsc_lm::PROFILE => pool.pancake_bsc_lm.is_some(),
                    _ => false,
                }
        };
        let ethereum_scope = |pool: &Pool| {
            pool.protocol == crate::v2_swap::PROFILE
                && pool.chain_key == "evm:1"
                && pool.v2.as_ref().is_some_and(|state| state.swap.is_some())
        };
        let uniswap_v3_scope = |pool: &Pool| {
            pool.chain_key == tip.chain_key && pool.protocol == "uniswap-v3" && pool.v3.is_some()
        };
        let sushi_scope = |pool: &Pool| {
            pool.chain_key == "evm:42161"
                && pool.protocol == "sushiswap-v2"
                && pool.v2.as_ref().is_some_and(|state| {
                    state.factory == "0xc35dadb65012ec5796536bd9864ed8773abc74c4"
                        && state.code_sha256
                            == "fb1fb4a7cf5d2213b95749762d7ab5268880008d5d0bcf1583df2aae021ceed0"
                })
        };
        let op_stack_v2_scope = |pool: &Pool| {
            pool.chain_key == tip.chain_key
                && pool.stable.is_some()
                && matches!(
                    (pool.chain_key.as_str(), pool.protocol.as_str()),
                    ("evm:10", "velodrome-v2-stable" | "velodrome-v2-volatile")
                        | ("evm:8453", "aerodrome-v2-stable" | "aerodrome-v2-volatile")
                )
        };
        let slipstream_scope = |pool: &Pool| {
            pool.chain_key == "evm:8453"
                && match pool.protocol.as_str() {
                    "aerodrome-slipstream" => pool.v3.is_some(),
                    crate::slipstream_context::PROFILE => pool.slipstream_context.is_some(),
                    _ => false,
                }
        };
        let lfj_scope = |pool: &Pool| {
            pool.chain_key == "evm:43114"
                && pool.protocol == crate::lfj::PROFILE
                && pool.lfj.is_some()
        };
        if (native_bnb && !pools.iter().any(pancake_scope))
            || (pancake_v3 && !pools.iter().any(pancake_v3_scope))
            || (native_ethereum && !pools.iter().any(ethereum_scope))
            || (uniswap_v3 && !pools.iter().any(uniswap_v3_scope))
            || (op_stack && !pools.iter().any(op_stack_v2_scope))
            || (slipstream && !pools.iter().any(slipstream_scope))
            || (sushi && !pools.iter().any(sushi_scope))
            || (lfj && !pools.iter().any(lfj_scope))
            || (full_cl && !pools.iter().any(|pool| self.complete_cl_covers(pool)))
        {
            return Err(err("FACT_POOL_SCOPE"));
        }
        let singleton_pools = if singleton_revision != 0 {
            let states = singleton_pool_states(pools, Some(&tip.chain_key));
            if states.is_empty() {
                return Err(err("FACT_POOL_SCOPE"));
            }
            states
        } else {
            BTreeMap::new()
        };
        let mut seen = BTreeSet::new();
        let mut last_sync = BTreeMap::new();
        let mut last_bin = BTreeMap::new();
        for (i, b) in self.blocks.iter().enumerate() {
            if !valid_block(&b.block, &tip.chain_key) {
                return Err(err("FACT_BLOCK_IDENTITY"));
            }
            if i > 0 {
                let p = &self.blocks[i - 1].block;
                if !b.block.extends(p) {
                    return Err(err("FACT_BLOCK_SEQUENCE"));
                }
            }
            let mut indices = BTreeSet::new();
            for (index, event) in b.liquidity.iter().enumerate() {
                let id = format!(
                    "{}/{}/{}/{}",
                    b.block.chain_key, b.block.hash, event.tx_index, event.log_index
                );
                let singleton_pool = singleton_pools.get(event.pool_id.as_str());
                let singleton_position = event.v4_position.is_some() || event.infinity_cl_position.is_some();
                if singleton_position && singleton_pool.is_none() {
                    return Err(err("FACT_POOL_SCOPE"));
                }
                let token_atoms = event.amount_unit == "token-atom";
                let cl_event = (cl_decoder.is_some() || full_cl) && token_atoms && event.concentrated.is_some();
                let pair_event =
                    pair_decoder.is_some() && token_atoms && event.concentrated.is_none()
                        && event.initialization.is_none();
                let init_event = (cl_init.is_some() || full_cl || singleton_pool.is_some())
                    && token_atoms && event.concentrated.is_none()
                    && event.initialization.is_some();
                let trident_event = liquidity_decoder.is_some()
                    && event.amount_unit == "bentobox-share"
                    && event.concentrated.is_none();
                if (!pair_event && !trident_event && !cl_event && !init_event && !singleton_position)
                    || event.initialization.is_some() != init_event
                    || event.event_id != id
                    || !seen.insert(&event.event_id)
                    || !indices.insert(event.log_index)
                    || !raw_hash(&event.tx_hash)
                {
                    return Err(err("FACT_LIQUIDITY_IDENTITY"));
                }
                if index > 0 {
                    let previous = &b.liquidity[index - 1];
                    if event.log_index <= previous.log_index || event.tx_index < previous.tx_index {
                        return Err(err("FACT_EVENT_SEQUENCE"));
                    }
                }
                let pool = pools
                    .iter()
                    .find(|pool| pool.pool_id == event.pool_id)
                    .ok_or_else(|| err("FACT_POOL_SCOPE"))?;
                if let Some(state) = singleton_pool {
                    if pool.token0 != event.token0 || pool.token1 != event.token1 {
                        return Err(err("FACT_POOL_SCOPE"));
                    }
                    validate_singleton_event(event, state, pool.protocol == "pancake-infinity-cl")?;
                    continue;
                }
                let op_pair = (op_stack || slipstream) && op_stack_v2_scope(pool);
                let pair = pool.protocol == "uniswap-v2"
                    || op_pair
                    || ((native_bnb || pancake_v3) && pancake_scope(pool))
                    || (native_ethereum && ethereum_scope(pool))
                    || ((uniswap_v3 || op_stack || slipstream || sushi)
                        && pool.protocol == crate::v2_swap::PROFILE
                        && pool.v2.as_ref().is_some_and(|state| state.swap.is_some()))
                    || (sushi && sushi_scope(pool));
                let cl = ((uniswap_v3 || op_stack || slipstream || sushi)
                    && uniswap_v3_scope(pool))
                    || (settlement && uniswap_v3_scope(pool))
                    || (pancake_v3 && pancake_v3_scope(pool))
                    || (slipstream && slipstream_scope(pool));
                let supported = (pair_event && pair)
                    || ((cl_event || init_event) && cl)
                    || (trident_event
                        && pool.protocol == crate::trident::PROFILE
                        && pool.trident_constant_product.is_some());
                if !supported
                    || pool.chain_key != b.block.chain_key
                    || pool.token0 != event.token0
                    || pool.token1 != event.token1
                {
                    return Err(err("FACT_POOL_SCOPE"));
                }
                if let Some(state) = &event.initialization {
                    if event.kind != "INITIALIZE"
                        || !event.sender.is_empty()
                        || !event.recipient.is_empty()
                        || event.amount0 != Amount::zero()
                        || event.amount1 != Amount::zero()
                        || state.liquidity != Amount::zero()
                    {
                        return Err(err("FACT_CL_INITIALIZATION"));
                    }
                    state.validate()?;
                } else if let Some(change) = &event.concentrated {
                    if !pool.concentrated_core().is_some_and(|core| {
                        core.tick_spacing > 0
                            && change.tick_lower % core.tick_spacing == 0
                            && change.tick_upper % core.tick_spacing == 0
                    }) {
                        return Err(err("FACT_CL_TICK_SPACING"));
                    }
                    let sender_valid = match event.kind.as_str() {
                        "MINT" => crate::protocols::validate_address(&event.sender).is_ok(),
                        "BURN" => event.sender.is_empty(),
                        _ => false,
                    };
                    if !sender_valid
                        || !event.recipient.is_empty()
                        || crate::protocols::validate_address(&change.owner).is_err()
                        || change.tick_lower < crate::v3::MIN_TICK
                        || change.tick_upper > crate::v3::MAX_TICK
                        || change.tick_lower >= change.tick_upper
                        || change.liquidity.0.bits() > 128
                    {
                        return Err(err("FACT_CL_LIQUIDITY"));
                    }
                } else {
                    match event.kind.as_str() {
                        "MINT" if pair_event && event.recipient.is_empty() => {
                            crate::protocols::validate_address(&event.sender)?;
                        }
                        "MINT" if pair_event => return Err(err("FACT_LIQUIDITY_PARTY")),
                        "MINT" | "BURN" => {
                            crate::protocols::validate_address(&event.sender)?;
                            crate::protocols::validate_address(&event.recipient)?;
                        }
                        "SYNC" if event.sender.is_empty() && event.recipient.is_empty() => {
                            if !op_pair
                                && (event.amount0.0.bits() > 112 || event.amount1.0.bits() > 112)
                            {
                                return Err(err("FACT_LIQUIDITY_AMOUNT"));
                            }
                        }
                        _ => return Err(err("FACT_LIQUIDITY_KIND")),
                    }
                }
                event.amount0.to_be_bytes()?;
                event.amount1.to_be_bytes()?;
                if event.kind == "SYNC" {
                    last_sync.insert(&event.pool_id, (event, pool));
                }
            }
            for (j, s) in b.swaps.iter().enumerate() {
                let id = format!(
                    "{}/{}/{}/{}",
                    b.block.chain_key, b.block.hash, s.tx_index, s.log_index
                );
                if s.event_id != id
                    || !seen.insert(&s.event_id)
                    || !indices.insert(s.log_index)
                    || !raw_hash(&s.tx_hash)
                    || s.pool_id.is_empty()
                    || s.token0.is_empty()
                    || s.token1.is_empty()
                    || s.token0 == s.token1
                {
                    return Err(err("FACT_EVENT_IDENTITY"));
                }
                if j > 0 {
                    let p = &b.swaps[j - 1];
                    if s.log_index <= p.log_index || s.tx_index < p.tx_index {
                        return Err(err("FACT_EVENT_SEQUENCE"));
                    }
                }
                let pool = pools
                    .iter()
                    .find(|p| p.pool_id == s.pool_id)
                    .ok_or_else(|| err("FACT_POOL_SCOPE"))?;
                if let Some(state) = singleton_pools.get(s.pool_id.as_str()) {
                    if pool.token0 != s.token0 || pool.token1 != s.token1 {
                        return Err(err("FACT_POOL_SCOPE"));
                    }
                    validate_singleton_swap(s, state, pool.protocol == "pancake-infinity-cl")?;
                    continue;
                }
                if s.infinity_fee.is_some() {
                    return Err(err("FACT_POOL_SCOPE"));
                }
                let settlement_pool = settlement
                    && pool.protocol == "uniswap-v3"
                    && pool.chain_key == "evm:43114"
                    && pool.v3.is_some();
                let supported_pool = pool.protocol == "uniswap-v2"
                    || ((native_bnb || pancake_v3) && pancake_scope(pool))
                    || (pancake_v3 && pancake_v3_scope(pool))
                    || (native_ethereum && ethereum_scope(pool))
                    || ((op_stack || slipstream) && op_stack_v2_scope(pool))
                    || (slipstream && slipstream_scope(pool))
                    || (sushi && sushi_scope(pool))
                    || (lfj && lfj_scope(pool))
                    || ((uniswap_v3 || op_stack || slipstream || sushi)
                        && (uniswap_v3_scope(pool)
                            || (pool.chain_key == tip.chain_key
                                && pool.protocol == crate::v2_swap::PROFILE
                                && pool.v2.as_ref().is_some_and(|state| state.swap.is_some()))))
                    || settlement_pool
                    || (trident
                        && pool.protocol == crate::trident::PROFILE
                        && pool.trident_constant_product.is_some());
                if !supported_pool || pool.token0 != s.token0 || pool.token1 != s.token1 {
                    return Err(err("FACT_POOL_SCOPE"));
                }
                if s.concentrated.is_some() != ((cl_swap.is_some() || cl_init.is_some() || full_cl) && pool.concentrated_core().is_some()) {
                    return Err(err("FACT_CL_SWAP_STATE"));
                }
                if let Some(state) = &s.concentrated {
                    state.validate()?;
                }
                if s.lfj_bin_id.is_some() != (lfj_bin_facts && lfj_scope(pool))
                    || s.lfj_bin_id.is_some_and(|id| id > 0xff_ffff)
                {
                    return Err(err("FACT_LFJ_BIN_ID"));
                }
                if (!s.amount_unit.is_empty() && (s.amount_unit != "bentobox-share" || !trident))
                    || (s.amount_unit == "bentobox-share")
                        != pool.trident_constant_product.is_some()
                {
                    return Err(err("FACT_AMOUNT_UNIT"));
                }
                if s.amount_unit == "bentobox-share"
                    && !(s.amount1_in == Amount::zero() && s.amount0_out == Amount::zero())
                    && !(s.amount0_in == Amount::zero() && s.amount1_out == Amount::zero())
                {
                    return Err(err("FACT_TRIDENT_SWAP_DIRECTION"));
                }
                for amount in [&s.amount0_in, &s.amount1_in, &s.amount0_out, &s.amount1_out] {
                    amount.to_be_bytes()?;
                }
                if let Some(bin) = s.lfj_bin_id {
                    let state = pool.lfj.as_ref().ok_or_else(|| err("FACT_POOL_SCOPE"))?;
                    last_bin.insert(&s.pool_id, (bin, state));
                }
            }
        }
        if self.blocks.last().is_some_and(|b| &b.block != tip) {
            return Err(err("FACT_TIP_MISMATCH"));
        }
        // Logs are ordered within each block, and block indices reset at each
        // settlement boundary. Compare only the last update for each pool.
        for (event, pool) in last_sync.into_values() {
            if event.amount_unit == "bentobox-share" {
                let state = pool
                    .trident_constant_product
                    .as_ref()
                    .ok_or_else(|| err("FACT_POOL_SCOPE"))?;
                if event.amount0 != state.tokens[0].reserve_shares
                    || event.amount1 != state.tokens[1].reserve_shares
                {
                    return Err(err("TRIDENT_SYNC_RESERVE_MISMATCH"));
                }
            } else if event.amount0 != pool.reserve0 || event.amount1 != pool.reserve1 {
                return Err(err("V2_SYNC_RESERVE_MISMATCH"));
            }
        }
        for (bin, state) in last_bin.into_values() {
            if u64::from(bin) != crate::lfj::field(&state.parameters, 232, 24) {
                return Err(err("LFJ_SWAP_ACTIVE_BIN_MISMATCH"));
            }
        }
        for (i, b) in self.reverted_blocks.iter().enumerate() {
            if !valid_block(b, &tip.chain_key) {
                return Err(err("FACT_REVERT_IDENTITY"));
            }
            if i > 0 {
                let p = &self.reverted_blocks[i - 1];
                if !p.extends(b) {
                    return Err(err("FACT_REVERT_SEQUENCE"));
                }
            }
        }
        if kind == "REORG_COMMIT" {
            let last = self
                .reverted_blocks
                .last()
                .ok_or_else(|| err("FACT_REVERT_REQUIRED"))?;
            if let Some(first) = self.blocks.first() {
                if first.block.number_or_slot != last.number_or_slot
                    || first.block.parent_hash != last.parent_hash
                {
                    return Err(err("FACT_REORG_ANCESTOR"));
                }
            } else if !last.extends(tip) {
                return Err(err("FACT_REORG_ANCESTOR"));
            }
        }
        if !singleton_pools.is_empty() {
            validate_singleton_transitions(&self.blocks, &singleton_pools, &BTreeMap::new(), false)?;
        }
        if cl_swap.is_some() || cl_init.is_some() || full_cl {
            self.validate_concentrated_swap_snapshots(pools)?;
        }
        Ok(())
    }

    fn validate_concentrated_swap_snapshots(&self, pools: &[Pool]) -> Result<()> {
        let cores = pools.iter().filter_map(|pool| {
            pool.concentrated_core().map(|core| (pool.pool_id.as_str(), core))
        }).collect::<BTreeMap<_, _>>();
        let mut last = BTreeMap::new();
        let mut initialized_ticks = BTreeMap::<&str, BTreeMap<i32, (BigInt, BigInt)>>::new();
        let mut seen_positions = BTreeSet::new();
        for block in &self.blocks {
            let mut initialized = BTreeMap::new();
            for event in &block.liquidity {
                if let Some(state) = &event.initialization {
                    let id = event.pool_id.as_str();
                    if !cores.contains_key(id) {
                        continue;
                    }
                    if last.contains_key(id) || seen_positions.contains(id) {
                        return Err(err("FACT_CL_INITIALIZATION_ORDER"));
                    }
                    initialized.insert(id, event.log_index);
                    initialized_ticks.insert(id, BTreeMap::new());
                    last.insert(id, (state, block.block.number_or_slot, event.log_index, state.liquidity.0.clone()));
                }
            }
            // Later swaps in the same block supersede previous anchors.
            for swap in &block.swaps {
                if initialized.get(swap.pool_id.as_str()).is_some_and(|index| swap.log_index <= *index) {
                    return Err(err("FACT_CL_INITIALIZATION_ORDER"));
                }
                if let Some(state) = &swap.concentrated {
                    if !cores.contains_key(swap.pool_id.as_str()) {
                        continue;
                    }
                    last.insert(swap.pool_id.as_str(), (state, block.block.number_or_slot, swap.log_index, state.liquidity.0.clone()));
                }
            }
            for event in &block.liquidity {
                let Some(change) = &event.concentrated else {
                    continue;
                };
                let id = event.pool_id.as_str();
                if initialized.get(id).is_some_and(|index| event.log_index <= *index) {
                    return Err(err("FACT_CL_INITIALIZATION_ORDER"));
                }
                seen_positions.insert(id);
                if let Some(ticks) = initialized_ticks.get_mut(id) {
                    let core = cores.get(id).ok_or_else(|| err("FACT_POOL_SCOPE"))?;
                    let sign = if event.kind == "BURN" { Sign::Minus } else { Sign::Plus };
                    let delta = BigInt::from_biguint(sign, change.liquidity.0.clone());
                    for (upper, tick) in [(false, change.tick_lower), (true, change.tick_upper)] {
                        if covers_position_tick(core, tick)
                            && !apply_position_tick(ticks.entry(tick).or_default(), &delta, upper)
                        {
                            return Err(err("V3_INITIALIZED_TICK_LIQUIDITY_WIDTH"));
                        }
                    }
                }
                let Some((state, number, index, liquidity)) = last.get_mut(id) else {
                    continue;
                };
                if (*number == block.block.number_or_slot && event.log_index <= *index)
                    || !(change.tick_lower..change.tick_upper).contains(&state.tick)
                {
                    continue;
                }
                if event.kind == "MINT" {
                    *liquidity += &change.liquidity.0;
                } else if *liquidity >= change.liquidity.0 {
                    *liquidity -= &change.liquidity.0;
                } else {
                    return Err(err("V3_ACTIVE_LIQUIDITY_WIDTH"));
                }
                if liquidity.bits() > 128 {
                    return Err(err("V3_ACTIVE_LIQUIDITY_WIDTH"));
                }
            }
        }
        for (id, (state, _, _, liquidity)) in last {
            let core = cores.get(id).ok_or_else(|| err("FACT_POOL_SCOPE"))?;
            if core.sqrt_price_x96 != state.sqrt_price_x96 || core.tick != state.tick {
                return Err(err("V3_PRICE_EVENT_MISMATCH"));
            }
            if core.liquidity.0 != liquidity {
                return Err(err("V3_ACTIVE_LIQUIDITY_MISMATCH"));
            }
            if let Some(ticks) = initialized_ticks.get(id) {
                if core.ticks.iter().any(|row| !ticks.contains_key(&row.tick)) {
                    return Err(err("V3_INITIALIZED_TICK_LIQUIDITY_MISMATCH"));
                }
                for (&tick, expected) in ticks {
                    if &position_tick_amounts(core, tick)? != expected {
                        return Err(err("V3_INITIALIZED_TICK_LIQUIDITY_MISMATCH"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn to_proto(&self) -> Result<wire::FactBatch> {
        let blocks = self
            .blocks
            .iter()
            .map(|b| {
                Ok(wire::FactBlock {
                    block: Some(to_block(&b.block)?),
                    liquidity: b
                        .liquidity
                        .iter()
                        .map(LiquidityFact::to_proto)
                        .collect::<Result<_>>()?,
                    swaps: b
                        .swaps
                        .iter()
                        .map(|s| {
                            Ok(wire::SwapFact {
                                infinity_fee: s.infinity_fee.as_ref().map(|fee| wire::InfinityClFactFee {
                                    total_pips: fee.total_pips,
                                    protocol_pips: fee.protocol_pips,
                                }),
                                concentrated: s.concentrated.as_ref().map(ConcentratedSwapState::to_proto).transpose()?,
                                lfj_bin_id: s.lfj_bin_id,
                                amount_unit: s.amount_unit.clone(),
                                event_id: s.event_id.clone(),
                                tx_hash: hex::decode(s.tx_hash.trim_start_matches("0x"))
                                    .map_err(|_| err("FACT_TX_WIDTH"))?,
                                tx_index: s.tx_index,
                                log_index: s.log_index,
                                pool_id: s.pool_id.clone(),
                                token0: s.token0.clone(),
                                token1: s.token1.clone(),
                                amount0_in: Some(to_amount(&s.amount0_in)?),
                                amount1_in: Some(to_amount(&s.amount1_in)?),
                                amount0_out: Some(to_amount(&s.amount0_out)?),
                                amount1_out: Some(to_amount(&s.amount1_out)?),
                            })
                        })
                        .collect::<Result<Vec<_>>>()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(wire::FactBatch {
            schema_version: self.schema_version,
            decoder_version: self.decoder_version.clone(),
            blocks,
            reverted_blocks: self
                .reverted_blocks
                .iter()
                .map(to_block)
                .collect::<Result<Vec<_>>>()?,
        })
    }
    pub fn from_proto(f: wire::FactBatch) -> Result<Self> {
        let blocks = f
            .blocks
            .into_iter()
            .map(|b| {
                Ok(FactBlock {
                    block: from_block(b.block.ok_or_else(|| err("FACT_BLOCK_REQUIRED"))?)?,
                    liquidity: b
                        .liquidity
                        .into_iter()
                        .map(LiquidityFact::from_proto)
                        .collect::<Result<_>>()?,
                    swaps: b
                        .swaps
                        .into_iter()
                        .map(|s| {
                            if s.tx_hash.len() != 32 {
                                return Err(err("FACT_TX_WIDTH"));
                            }
                            Ok(SwapFact {
                                infinity_fee: s.infinity_fee.map(|fee| InfinityClFactFee {
                                    total_pips: fee.total_pips,
                                    protocol_pips: fee.protocol_pips,
                                }),
                                concentrated: s.concentrated.map(ConcentratedSwapState::from_proto).transpose()?,
                                lfj_bin_id: s.lfj_bin_id,
                                amount_unit: s.amount_unit,
                                event_id: s.event_id,
                                tx_hash: format!("0x{}", hex::encode(s.tx_hash)),
                                tx_index: s.tx_index,
                                log_index: s.log_index,
                                pool_id: s.pool_id,
                                token0: s.token0,
                                token1: s.token1,
                                amount0_in: from_amount(s.amount0_in)?,
                                amount1_in: from_amount(s.amount1_in)?,
                                amount0_out: from_amount(s.amount0_out)?,
                                amount1_out: from_amount(s.amount1_out)?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            schema_version: f.schema_version,
            decoder_version: f.decoder_version,
            blocks,
            reverted_blocks: f
                .reverted_blocks
                .into_iter()
                .map(from_block)
                .collect::<Result<Vec<_>>>()?,
        })
    }
}
impl LiquidityFact {
    fn to_proto(&self) -> Result<wire::LiquidityFact> {
        let position = self.v4_position.is_some() || self.infinity_cl_position.is_some();
        Ok(wire::LiquidityFact {
            v4_position: self.v4_position.as_ref().map(SingletonPositionChange::to_proto).transpose()?,
            infinity_cl_position: self.infinity_cl_position.as_ref().map(SingletonPositionChange::to_proto).transpose()?,
            initialization: self.initialization.as_ref().map(ConcentratedSwapState::to_proto).transpose()?,
            concentrated: self
                .concentrated
                .as_ref()
                .map(|change| {
                    Ok::<_, crate::Error>(wire::ConcentratedLiquidityChange {
                        owner: change.owner.clone(),
                        tick_lower: change.tick_lower,
                        tick_upper: change.tick_upper,
                        liquidity: Some(to_amount(&change.liquidity)?),
                    })
                })
                .transpose()?,
            event_id: self.event_id.clone(),
            tx_hash: hex::decode(self.tx_hash.trim_start_matches("0x"))
                .map_err(|_| err("FACT_TX_WIDTH"))?,
            tx_index: self.tx_index,
            log_index: self.log_index,
            pool_id: self.pool_id.clone(),
            token0: self.token0.clone(),
            token1: self.token1.clone(),
            kind: self.kind.clone(),
            sender: self.sender.clone(),
            recipient: self.recipient.clone(),
            amount0: if position { None } else { Some(to_amount(&self.amount0)?) },
            amount1: if position { None } else { Some(to_amount(&self.amount1)?) },
            amount_unit: self.amount_unit.clone(),
        })
    }

    fn from_proto(value: wire::LiquidityFact) -> Result<Self> {
        if value.tx_hash.len() != 32 {
            return Err(err("FACT_TX_WIDTH"));
        }
        let position = value.v4_position.is_some() || value.infinity_cl_position.is_some();
        if position && (value.amount0.is_some() || value.amount1.is_some()) {
            return Err(err("FACT_POSITION_AMOUNT"));
        }
        Ok(Self {
            v4_position: value.v4_position.map(SingletonPositionChange::from_proto).transpose()?,
            infinity_cl_position: value.infinity_cl_position.map(SingletonPositionChange::from_proto).transpose()?,
            initialization: value.initialization.map(ConcentratedSwapState::from_proto).transpose()?,
            concentrated: value
                .concentrated
                .map(|change| {
                    Ok::<_, crate::Error>(ConcentratedLiquidityChange {
                        owner: change.owner,
                        tick_lower: change.tick_lower,
                        tick_upper: change.tick_upper,
                        liquidity: from_amount(change.liquidity)?,
                    })
                })
                .transpose()?,
            event_id: value.event_id,
            tx_hash: format!("0x{}", hex::encode(value.tx_hash)),
            tx_index: value.tx_index,
            log_index: value.log_index,
            pool_id: value.pool_id,
            token0: value.token0,
            token1: value.token1,
            kind: value.kind,
            sender: value.sender,
            recipient: value.recipient,
            amount0: if position { Amount::zero() } else { from_amount(value.amount0)? },
            amount1: if position { Amount::zero() } else { from_amount(value.amount1)? },
            amount_unit: value.amount_unit,
        })
    }
}
fn to_amount(a: &Amount) -> Result<wire::Amount> {
    Ok(wire::Amount {
        uint256_be: a.to_be_bytes()?.to_vec(),
    })
}
fn from_amount(a: Option<wire::Amount>) -> Result<Amount> {
    Amount::from_be_bytes(&a.ok_or_else(|| err("FACT_AMOUNT_REQUIRED"))?.uint256_be)
}
fn to_block(b: &BlockRef) -> Result<wire::BlockRef> {
    Ok(wire::BlockRef {
        chain_key: b.chain_key.clone(),
        number_or_slot: b.number_or_slot,
        hash: hex::decode(b.hash.trim_start_matches("0x")).map_err(|_| err("FACT_HASH_WIDTH"))?,
        parent_hash: hex::decode(b.parent_hash.trim_start_matches("0x"))
            .map_err(|_| err("FACT_HASH_WIDTH"))?,
        timestamp_ms: b.timestamp_ms,
    })
}
fn from_block(b: wire::BlockRef) -> Result<BlockRef> {
    if b.hash.len() != 32 || b.parent_hash.len() != 32 {
        return Err(err("FACT_HASH_WIDTH"));
    }
    Ok(BlockRef {
        chain_key: b.chain_key,
        number_or_slot: b.number_or_slot,
        hash: format!("0x{}", hex::encode(b.hash)),
        parent_hash: format!("0x{}", hex::encode(b.parent_hash)),
        timestamp_ms: b.timestamp_ms,
    })
}
