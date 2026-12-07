use super::*;
use revm::primitives::Log;
use xone_protocol_math::v2_complete;

pub(super) fn swap_topic() -> B256 {
    keccak256("Swap(address,uint256,uint256,uint256,uint256,address)")
}

/// Replays one original Pair swap. Swap's logged input includes any unsynced
/// token balance; the Router's priced input excludes that pre-existing balance.
pub(super) fn project(
    pool: &Pool,
    swap: &Log,
    sync: Option<&Log>,
    exact_out: bool,
    timestamp: u64,
) -> Result<Option<Pool>> {
    let Some(sync) = sync.filter(|log| {
        log.address == swap.address && log.data.topics() == [keccak256("Sync(uint112,uint112)")]
    }) else {
        return Ok(None);
    };
    let reserves = sync.data.data.as_ref();
    let data = swap.data.data.as_ref();
    if reserves.len() != 64 || data.len() != 128 {
        return Ok(None);
    }
    let Some(state) = pool.v2.as_ref().and_then(|v2| v2.swap.as_ref()) else {
        return Ok(None);
    };
    let reserve0 = U256::from_be_slice(&reserves[..32]);
    let reserve1 = U256::from_be_slice(&reserves[32..]);
    let out0 = U256::from_be_slice(&data[64..96]);
    let out1 = U256::from_be_slice(&data[96..]);
    let zero_for_one = out0.is_zero();
    if zero_for_one == out1.is_zero() {
        return Ok(None);
    }
    let observed0 = U256::from_be_slice(&data[..32]);
    let observed1 = U256::from_be_slice(&data[32..64]);
    if observed0
        != reserve0
            .saturating_add(out0)
            .saturating_sub(amount(&pool.reserve0)?)
        || observed1
            != reserve1
                .saturating_add(out1)
                .saturating_sub(amount(&pool.reserve1)?)
    {
        return Ok(None);
    }
    let paid = if zero_for_one {
        reserve0.checked_sub(amount(&state.raw_balance0)?)
    } else {
        reserve1.checked_sub(amount(&state.raw_balance1)?)
    };
    let Some(paid) = paid.filter(|value| !value.is_zero()) else {
        return Ok(None);
    };
    let paid = as_amount(paid)?;
    let received = as_amount(if zero_for_one { out1 } else { out0 })?;
    let projection = if exact_out {
        v2_complete::quote_exact_out(pool, &received, zero_for_one, timestamp)
    } else {
        v2_complete::quote_exact_in_at(pool, &paid, zero_for_one, timestamp)
    };
    let Ok(projected) = projection else {
        return Ok(None);
    };
    if projected.consumed_in != paid
        || projected.amount_out != received
        || amount(&projected.next_pool.reserve0)? != reserve0
        || amount(&projected.next_pool.reserve1)? != reserve1
    {
        return Ok(None);
    }
    Ok(Some(projected.next_pool))
}

pub(super) fn replay<'a>(
    pools: &[&Pool],
    logs: &[Log],
    expected_order: impl IntoIterator<Item = &'a String>,
    exact_out: bool,
    timestamp: u64,
    control: &core::ExecutionControl,
) -> Result<Option<BTreeMap<String, Pool>>> {
    let topic = swap_topic();
    let mut events = logs
        .iter()
        .enumerate()
        .filter(|(_, log)| log.data.topics().first() == Some(&topic));
    let mut updated = BTreeMap::new();
    for id in expected_order {
        control_check(control, "v2_post_swap_state")?;
        let Some((index, swap)) = events
            .next()
            .filter(|(_, log)| format!("{:#x}", log.address) == *id)
        else {
            return Ok(None);
        };
        let Some(pool) = updated
            .get(id)
            .or_else(|| pools.iter().copied().find(|pool| pool.pool_id == *id))
        else {
            return Ok(None);
        };
        let sync = index.checked_sub(1).and_then(|previous| logs.get(previous));
        let Some(next_pool) = project(pool, swap, sync, exact_out, timestamp)? else {
            return Ok(None);
        };
        updated.insert(id.clone(), next_pool);
    }
    Ok(events.next().is_none().then_some(updated))
}
