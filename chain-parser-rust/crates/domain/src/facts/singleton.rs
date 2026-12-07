use super::{
    apply_position_tick, raw_hash, ConcentratedSwapState, FactBlock, LiquidityFact,
    SingletonPositionChange, SwapFact,
};
use crate::{err, singleton::SingletonCLState, Amount, Result};
use num_bigint::BigInt;
use std::collections::BTreeMap;

pub(super) fn validate_singleton_swap(
    swap: &SwapFact,
    pool: &SingletonCLState,
    infinity: bool,
) -> Result<()> {
    if !swap.amount_unit.is_empty()
        || swap.lfj_bin_id.is_some()
        || swap.infinity_fee.is_some() != infinity
    {
        return Err(err("FACT_POOL_SCOPE"));
    }
    if let Some(fee) = &swap.infinity_fee {
        if fee.protocol_pips > 4000
            || fee.total_pips
                != pool.lp_fee + fee.protocol_pips - pool.lp_fee * fee.protocol_pips / 1_000_000
        {
            return Err(err("FACT_INFINITY_CL_FEE"));
        }
    }
    let zero = Amount::zero();
    let in0 = swap.amount0_in != zero;
    let in1 = swap.amount1_in != zero;
    if (in0 && in1) || (swap.amount0_out != zero && !in1) || (swap.amount1_out != zero && !in0) {
        return Err(err("SINGLETON_HISTORY_SWAP_DIRECTION"));
    }
    let input_limit = num_bigint::BigUint::from(1u8) << 127usize;
    if swap.amount0_in.0 > input_limit
        || swap.amount1_in.0 > input_limit
        || swap.amount0_out.0.bits() > 127
        || swap.amount1_out.0.bits() > 127
    {
        return Err(err("SINGLETON_SWAP_AMOUNT_WIDTH"));
    }
    swap.concentrated
        .as_ref()
        .ok_or_else(|| err("FACT_CL_SWAP_STATE"))?
        .validate()
}

pub(super) fn validate_singleton_event(
    event: &LiquidityFact,
    pool: &SingletonCLState,
    infinity: bool,
) -> Result<()> {
    if event.concentrated.is_some()
        || !event.sender.is_empty()
        || !event.recipient.is_empty()
        || event.amount0 != Amount::zero()
        || event.amount1 != Amount::zero()
    {
        return Err(err("FACT_POOL_SCOPE"));
    }
    match (
        &event.initialization,
        &event.v4_position,
        &event.infinity_cl_position,
    ) {
        (Some(initial), None, None)
            if event.kind == "INITIALIZE"
                && event.amount_unit == "token-atom"
                && initial.liquidity == Amount::zero() =>
        {
            initial.validate()?;
            if initial.sqrt_price_x96.0 == crate::v3::sqrt_ratio_at_tick(initial.tick + 1)? {
                return Err(err("SINGLETON_HISTORY_INITIALIZE_TICK"));
            }
            Ok(())
        }
        (None, Some(position), None) if !infinity => validate_position(event, pool, position),
        (None, None, Some(position)) if infinity => validate_position(event, pool, position),
        _ => Err(err("FACT_POOL_SCOPE")),
    }
}

fn validate_position(
    event: &LiquidityFact,
    pool: &SingletonCLState,
    position: &SingletonPositionChange,
) -> Result<()> {
    let spacing = pool.core.tick_spacing;
    if event.kind != "MODIFY_LIQUIDITY"
        || !event.amount_unit.is_empty()
        || spacing <= 0
        || position.tick_lower % spacing != 0
        || position.tick_upper % spacing != 0
        || position.tick_lower < crate::v3::MIN_TICK
        || position.tick_upper > crate::v3::MAX_TICK
        || position.tick_lower >= position.tick_upper
        || !raw_hash(&position.salt)
        || crate::protocols::validate_address(&position.owner).is_err()
        || position.liquidity_delta.len() > 40
    {
        return Err(err("FACT_V4_POSITION"));
    }
    let delta = crate::v3::parse_liquidity_net(&position.liquidity_delta)?;
    if delta.to_string() != position.liquidity_delta {
        return Err(err("FACT_V4_POSITION"));
    }
    Ok(())
}

enum Event<'a> {
    Swap(&'a SwapFact),
    Initialize(&'a ConcentratedSwapState),
    Position(&'a SingletonPositionChange),
}

pub(super) fn validate_singleton_transitions(
    blocks: &[FactBlock],
    pools: &BTreeMap<&str, &SingletonCLState>,
) -> Result<()> {
    let mut streams = BTreeMap::<_, Vec<_>>::new();
    for block in blocks {
        let mut events = Vec::new();
        for swap in &block.swaps {
            if pools.contains_key(swap.pool_id.as_str()) {
                events.push((swap.log_index, swap.pool_id.as_str(), Event::Swap(swap)));
            }
        }
        for row in &block.liquidity {
            if pools.contains_key(row.pool_id.as_str()) {
                let event = if let Some(state) = &row.initialization {
                    Event::Initialize(state)
                } else {
                    Event::Position(
                        row.v4_position
                            .as_ref()
                            .or(row.infinity_cl_position.as_ref())
                            .ok_or_else(|| err("FACT_POOL_SCOPE"))?,
                    )
                };
                events.push((row.log_index, row.pool_id.as_str(), event));
            }
        }
        events.sort_unstable_by_key(|entry| entry.0);
        for (_, id, event) in events {
            streams.entry(id).or_default().push(event);
        }
    }
    for (id, stream) in streams {
        replay(&stream, pools[id])?;
    }
    Ok(())
}

// Compressed tick indices keep the cost of each swap independent of the
// number of positions in the receipt window.
struct TickDeltas {
    ticks: Vec<i32>,
    sums: Vec<BigInt>,
}

impl TickDeltas {
    fn new(stream: &[Event<'_>]) -> Self {
        let mut ticks = Vec::new();
        for event in stream {
            if let Event::Position(position) = event {
                ticks.extend([position.tick_lower, position.tick_upper]);
            }
        }
        ticks.sort_unstable();
        ticks.dedup();
        Self {
            sums: vec![BigInt::default(); ticks.len() + 1],
            ticks,
        }
    }

    fn add(&mut self, tick: i32, delta: &BigInt) {
        let mut index = self.ticks.partition_point(|row| *row < tick) + 1;
        while index < self.sums.len() {
            self.sums[index] += delta;
            index += index & index.wrapping_neg();
        }
    }

    fn active(&self, tick: i32) -> BigInt {
        let mut index = self.ticks.partition_point(|row| *row <= tick);
        let mut total = BigInt::default();
        while index > 0 {
            total += &self.sums[index];
            index &= index - 1;
        }
        total
    }
}

fn replay(stream: &[Event<'_>], pool: &SingletonCLState) -> Result<()> {
    let mut anchor: Option<(&ConcentratedSwapState, BigInt)> = None;
    let mut ticks = None;
    let mut positions = BTreeMap::<_, BigInt>::new();
    let mut boundaries = BTreeMap::<_, (BigInt, BigInt)>::new();
    let core = &pool.core;
    let zero = Amount::zero();
    for (index, event) in stream.iter().enumerate() {
        match event {
            Event::Initialize(state) => {
                if index != 0 {
                    return Err(err("SINGLETON_INITIALIZATION_ORDER"));
                }
                anchor = Some((state, BigInt::default()));
                ticks = Some(TickDeltas::new(stream));
            }
            Event::Swap(swap) => {
                let state = swap
                    .concentrated
                    .as_ref()
                    .ok_or_else(|| err("FACT_CL_SWAP_STATE"))?;
                let active = BigInt::from(state.liquidity.0.clone());
                if let Some((prior, previous_liquidity)) = &anchor {
                    if (state.sqrt_price_x96 > prior.sqrt_price_x96
                        && (swap.amount0_in != zero || swap.amount1_out != zero))
                        || (state.sqrt_price_x96 < prior.sqrt_price_x96
                            && (swap.amount1_in != zero || swap.amount0_out != zero))
                    {
                        return Err(err("SINGLETON_SWAP_PRICE_DIRECTION"));
                    }
                    if ticks.as_ref().map_or_else(
                        || prior.tick == state.tick && previous_liquidity != &active,
                        |ticks| ticks.active(state.tick) != active,
                    ) {
                        return Err(err("SINGLETON_SWAP_ACTIVE_LIQUIDITY"));
                    }
                }
                anchor = Some((state, active));
            }
            Event::Position(position) => {
                let delta =
                    BigInt::from(crate::v3::parse_liquidity_net(&position.liquidity_delta)?);
                if let Some(ticks) = &mut ticks {
                    let balance = positions
                        .entry((
                            &position.owner,
                            &position.salt,
                            position.tick_lower,
                            position.tick_upper,
                        ))
                        .or_default();
                    *balance += &delta;
                    if balance.sign() == num_bigint::Sign::Minus || balance.bits() > 128 {
                        return Err(err("SINGLETON_POSITION_LIQUIDITY"));
                    }
                    ticks.add(position.tick_lower, &delta);
                    ticks.add(position.tick_upper, &(-&delta));
                    for (upper, tick) in [(false, position.tick_lower), (true, position.tick_upper)]
                    {
                        let word = (tick / core.tick_spacing).div_euclid(256);
                        if core
                            .tick_words
                            .binary_search_by_key(&word, |row| row.word_pos)
                            .is_ok()
                            && !apply_position_tick(
                                boundaries.entry(tick).or_default(),
                                &delta,
                                upper,
                            )
                        {
                            return Err(err("SINGLETON_TICK_LIQUIDITY_WIDTH"));
                        }
                    }
                }
                if let Some((state, active)) = &mut anchor {
                    if (position.tick_lower..position.tick_upper).contains(&state.tick) {
                        *active += &delta;
                        if active.sign() == num_bigint::Sign::Minus || active.bits() > 128 {
                            return Err(err("SINGLETON_ACTIVE_LIQUIDITY"));
                        }
                    }
                }
            }
        }
    }
    if let Some((state, active)) = anchor {
        if core.tick != state.tick
            || core.sqrt_price_x96 != state.sqrt_price_x96
            || active != BigInt::from(core.liquidity.0.clone())
        {
            return Err(err("SINGLETON_SNAPSHOT_RECEIPT_MISMATCH"));
        }
    }
    if ticks.is_some() {
        for row in &core.ticks {
            let actual = (
                BigInt::from(row.liquidity_gross.0.clone()),
                BigInt::from(crate::v3::parse_liquidity_net(&row.liquidity_net)?),
            );
            if boundaries.remove(&row.tick) != Some(actual) {
                return Err(err("SINGLETON_SNAPSHOT_TICK_MISMATCH"));
            }
        }
        if boundaries
            .into_values()
            .any(|(gross, net)| gross != BigInt::default() || net != BigInt::default())
        {
            return Err(err("SINGLETON_SNAPSHOT_TICK_MISMATCH"));
        }
    }
    Ok(())
}
