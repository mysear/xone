use super::{reserves_valid, swap_inputs, update_price_accumulators};
use num_traits::Zero;
use std::collections::BTreeMap;
use xone_domain::{
    err,
    facts::{FactBatch, LiquidityFact},
    v2_swap::{V2SwapState, PAIR_CODE_SHA256, PANCAKE_PAIR_CODE_SHA256, PROFILE},
    Amount, Pool, Result,
};

struct PairReplay<'a> {
    reserves: [&'a Amount; 2],
    clock: V2SwapState,
    child_clock: &'a V2SwapState,
    check_clock: bool,
    child_reserves: [&'a Amount; 2],
}

struct Sync<'a> {
    event: &'a LiquidityFact,
    before: [&'a Amount; 2],
}

impl<'a> Sync<'a> {
    fn reserves(&self) -> [&'a Amount; 2] {
        [&self.event.amount0, &self.event.amount1]
    }
}

fn preceding_sync<'a, 'b>(
    syncs: &'a BTreeMap<u64, Sync<'b>>,
    pool: &str,
    tx_hash: &str,
    tx_index: u64,
    log_index: u64,
) -> Result<&'a Sync<'b>> {
    log_index
        .checked_sub(1)
        .and_then(|index| syncs.get(&index))
        .filter(|sync| {
            sync.event.pool_id == pool
                && sync.event.tx_hash == tx_hash
                && sync.event.tx_index == tx_index
        })
        .ok_or_else(|| err("FACT_V2_COMPLETE_SYNC_REQUIRED"))
}

/// Replay already validated facts from a committed parent to its child.
pub fn validate_parent_receipts(parent: &[Pool], child: &[Pool], facts: &FactBatch) -> Result<()> {
    let mut versions = facts.decoder_version.split('+');
    let base = versions.next().unwrap_or_default();
    if !versions.any(|v| v == "pair-liquidity/1") || facts.blocks.is_empty() {
        return Ok(());
    }
    let known: BTreeMap<_, _> = parent
        .iter()
        .filter(|pool| pool.protocol == PROFILE || pool.has_pancake_v2_swap())
        .map(|pool| (pool.pool_id.as_str(), pool))
        .collect();
    let mut pairs = BTreeMap::new();
    for pool in child
        .iter()
        .filter(|pool| pool.protocol == PROFILE || pool.has_pancake_v2_swap())
    {
        let Some(prior) = known.get(pool.pool_id.as_str()) else {
            continue;
        };
        let mismatch = || err("FACT_V2_COMPLETE_POOL_IDENTITY");
        let before = prior.v2.as_ref().ok_or_else(mismatch)?;
        let after = pool.v2.as_ref().ok_or_else(mismatch)?;
        let code = if pool.has_pancake_v2_swap() {
            PANCAKE_PAIR_CODE_SHA256
        } else {
            PAIR_CODE_SHA256
        };
        if prior.protocol != pool.protocol
            || prior.token0 != pool.token0
            || prior.token1 != pool.token1
            || before.factory != after.factory
            || before.code_sha256 != code
            || after.code_sha256 != before.code_sha256
        {
            return Err(mismatch());
        }
        pairs.insert(
            pool.pool_id.as_str(),
            PairReplay {
                reserves: [&prior.reserve0, &prior.reserve1],
                clock: before.swap.as_ref().ok_or_else(mismatch)?.clone(),
                child_clock: after.swap.as_ref().ok_or_else(mismatch)?,
                // A quiet block constrains only pairs in the decoder's scope.
                check_clock: match base {
                    "evm-v2-swap/2" | "bsc-pancake-swaps/1" => pool.has_pancake_v2_swap(),
                    "ethereum-uniswap-v2-swap/1"
                    | "uniswap-v2-v3-swaps/1"
                    | "op-stack-v2-v3-swaps/1"
                    | "base-slipstream-swaps/1"
                    | "arbitrum-sushiswap-v2-swaps/1" => pool.protocol == PROFILE,
                    _ => false,
                },
                child_reserves: [&pool.reserve0, &pool.reserve1],
            },
        );
    }
    if pairs.is_empty() {
        return Ok(());
    }

    for block in &facts.blocks {
        let timestamp = (block.block.timestamp_ms / 1000) as u32;
        let mut syncs = BTreeMap::new();
        for event in &block.liquidity {
            let Some(pair) = pairs.get_mut(event.pool_id.as_str()) else {
                continue;
            };
            match event.kind.as_str() {
                "SYNC" => {
                    let sync = Sync {
                        event,
                        before: pair.reserves,
                    };
                    let reserves = sync.reserves();
                    reserves_valid(reserves)?;
                    update_price_accumulators(&mut pair.clock, pair.reserves, timestamp);
                    pair.reserves = reserves;
                    pair.check_clock = true;
                    syncs.insert(event.log_index, sync);
                }
                "MINT" | "BURN" => {
                    let sync = preceding_sync(
                        &syncs,
                        &event.pool_id,
                        &event.tx_hash,
                        event.tx_index,
                        event.log_index,
                    )?;
                    if event.kind == "MINT" {
                        for ((before, after), amount) in sync
                            .before
                            .into_iter()
                            .zip(sync.reserves())
                            .zip([&event.amount0, &event.amount1])
                        {
                            if amount.0.is_zero() || &before.0 + &amount.0 != after.0 {
                                return Err(err("FACT_V2_COMPLETE_MINT_RESERVES"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        for swap in &block.swaps {
            let Some(pair) = pairs.get(swap.pool_id.as_str()) else {
                continue;
            };
            let sync = preceding_sync(
                &syncs,
                &swap.pool_id,
                &swap.tx_hash,
                swap.tx_index,
                swap.log_index,
            )?;
            let [incoming0, incoming1] = swap_inputs(
                sync.before,
                [&swap.amount0_out, &swap.amount1_out],
                sync.reserves(),
                pair.clock.swap_fee()?,
            )?;
            if incoming0 != swap.amount0_in || incoming1 != swap.amount1_in {
                return Err(err("FACT_V2_COMPLETE_SWAP_INPUT"));
            }
        }
    }

    // Without Sync, transfers can change token balances but never the pair's
    // stored reserves, last-update timestamp or cumulative prices.
    for pair in pairs.values().filter(|pair| pair.check_clock) {
        if pair.reserves != pair.child_reserves {
            return Err(err("V2_SYNC_RESERVE_MISMATCH"));
        }
        if pair.clock.block_timestamp_last != pair.child_clock.block_timestamp_last
            || pair.clock.price0_cumulative_last != pair.child_clock.price0_cumulative_last
            || pair.clock.price1_cumulative_last != pair.child_clock.price1_cumulative_last
        {
            return Err(err("FACT_V2_COMPLETE_POST_CLOCK"));
        }
    }
    Ok(())
}
