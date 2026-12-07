use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{err, facts::FactBatch, Pool, Result};

/// Reconcile position changes against the parent when no swap changed the
/// pool's price or tick. A settlement batch may cover several executed blocks.
pub(super) fn check(parent: &[Pool], child: &[Pool], facts: &FactBatch) -> Result<()> {
    facts.validate_singleton_parent_transition(parent, child)?;
    facts.validate_swap_crossings(parent)?;
    facts.validate_tick_transition(parent, child)?;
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
    let mut swapped = facts
        .blocks
        .iter()
        .flat_map(|block| block.swaps.iter().map(|event| event.pool_id.as_str()))
        .collect::<BTreeSet<_>>();
    swapped.extend(facts.blocks.iter().flat_map(|block| {
        block.liquidity.iter().filter_map(|event| {
            event.initialization.as_ref().map(|_| event.pool_id.as_str())
        })
    }));
    let before = parent
        .iter()
        .filter_map(|pool| {
            pool.concentrated_core()
                .map(|state| (pool.pool_id.as_str(), state))
        })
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
            let next = pool
                .concentrated_core()
                .ok_or_else(|| err("V3_PARENT_LIQUIDITY_MISMATCH"))?;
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
