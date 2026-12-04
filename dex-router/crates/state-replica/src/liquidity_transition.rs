use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{err, facts::FactBatch, v3::V3State, Pool, Result};

/// Reconcile position changes against the parent when no swap changed the
/// pool's price or tick. A settlement batch may cover several executed blocks.
pub(super) fn check(parent: &[Pool], child: &[Pool], facts: &FactBatch) -> Result<()> {
    let positions = || {
        facts.blocks.iter().flat_map(|block| {
            block
                .liquidity
                .iter()
                .filter_map(|event| event.concentrated.as_ref().map(|change| (event, change)))
        })
    };
    if positions().next().is_none() {
        return Ok(());
    }
    let swapped = facts
        .blocks
        .iter()
        .flat_map(|block| block.swaps.iter().map(|event| event.pool_id.as_str()))
        .collect::<BTreeSet<_>>();
    let before = parent
        .iter()
        .filter_map(|pool| core(pool).map(|state| (pool.pool_id.as_str(), state)))
        .collect::<BTreeMap<_, _>>();
    let mut active = BTreeMap::new();
    for (event, change) in positions() {
        let id = event.pool_id.as_str();
        let Some(prior) = before.get(id).filter(|_| !swapped.contains(id)) else {
            continue;
        };
        let value = active
            .entry(id)
            .or_insert_with(|| prior.liquidity.0.clone());
        if !(change.tick_lower..change.tick_upper).contains(&prior.tick) {
            continue;
        }
        if event.kind == "MINT" {
            *value += &change.liquidity.0;
        } else if *value >= change.liquidity.0 {
            *value -= &change.liquidity.0;
        } else {
            return Err(err("V3_PARENT_LIQUIDITY_WIDTH"));
        }
        if value.bits() > 128 {
            return Err(err("V3_PARENT_LIQUIDITY_WIDTH"));
        }
    }
    for pool in child {
        let id = pool.pool_id.as_str();
        if let Some(amount) = active.get(id) {
            let prior = before[id];
            let next = core(pool).ok_or_else(|| err("V3_PARENT_LIQUIDITY_MISMATCH"))?;
            if next.tick != prior.tick
                || next.sqrt_price_x96 != prior.sqrt_price_x96
                || &next.liquidity.0 != amount
            {
                return Err(err("V3_PARENT_LIQUIDITY_MISMATCH"));
            }
        }
    }
    Ok(())
}

fn core(pool: &Pool) -> Option<&V3State> {
    pool.v3
        .as_ref()
        .or_else(|| pool.pancake_bsc_lm.as_ref().map(|state| &state.ledger.core))
        .or_else(|| pool.pancake_lm.as_ref().map(|state| &state.core))
        .or_else(|| pool.slipstream_context.as_ref().map(|state| &state.core))
}
