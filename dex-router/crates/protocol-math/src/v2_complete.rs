//! Original Uniswap and Pancake V2 router amounts and Pair.swap settlement.
//! Source-bank metadata is immutable. Explicit-clock transitions are derived
//! contract writes, not a new canonical bank; routing uses one current-bank clock.
use crate::Swap;
use memo::Kind;
use ruint::aliases::U256;
use xone_domain::{
    err,
    v2_swap::{V2SwapState, PROFILE},
    Amount, Pool, Result,
};

#[cfg(test)]
mod differential;
mod fixed;
mod memo;
mod receipt;
pub(crate) use memo::with_swap_cache;
pub use receipt::validate_parent_receipts;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    pub reserve0: Amount,
    pub reserve1: Amount,
    pub state: V2SwapState,
    pub amount0_in: Amount,
    pub amount1_in: Amount,
    pub amount0_out: Amount,
    pub amount1_out: Amount,
}

fn reserves_valid(reserves: [&Amount; 2]) -> Result<()> {
    if reserves.iter().any(|r| r.0.bits() > 112) {
        return Err(err("V2_SWAP_RESERVE_WIDTH"));
    }
    Ok(())
}

fn write_state(
    state: &mut V2SwapState,
    reserves: [U256; 2],
    balances: [U256; 2],
    timestamp: u32,
) {
    fixed::assign(&mut state.raw_balance0, balances[0]);
    fixed::assign(&mut state.raw_balance1, balances[1]);
    fixed::update_price_accumulators(state, reserves, timestamp);
}

fn transition(
    source: &V2SwapState,
    reserves: [U256; 2],
    balances: [U256; 2],
    inputs: [U256; 2],
    outputs: [U256; 2],
    timestamp: u32,
) -> Transition {
    let mut state = source.clone();
    write_state(&mut state, reserves, balances, timestamp);
    Transition {
        reserve0: fixed::amount(balances[0]),
        reserve1: fixed::amount(balances[1]),
        state,
        amount0_in: fixed::amount(inputs[0]),
        amount1_in: fixed::amount(inputs[1]),
        amount0_out: fixed::amount(outputs[0]),
        amount1_out: fixed::amount(outputs[1]),
    }
}

/// Settle the exact raw balances observed after outgoing transfers and any
/// caller funding. This models Pair.swap, including donated inputs on both sides.
/// Reuse the explicitly selected execution clock for every step of one plan.
pub fn settle_swap(
    reserves: [&Amount; 2],
    source: &V2SwapState,
    outputs: [&Amount; 2],
    balances_after: [&Amount; 2],
    execution_timestamp: u64,
) -> Result<Transition> {
    source.validate()?;
    reserves_valid(reserves)?;
    let fee = source.swap_fee()?;
    fixed::check_clock(source, execution_timestamp)?;
    let reserves = reserves.map(fixed::word);
    let outputs = fixed::pair(outputs)?;
    let balances = fixed::pair(balances_after)?;
    let inputs = fixed::swap_inputs(reserves, outputs, balances, fee)?;
    Ok(transition(
        source,
        reserves,
        balances,
        inputs,
        outputs,
        execution_timestamp as u32,
    ))
}

/// Original Router getAmountOut followed by full standard-token Pair settlement.
/// This explicit clock is for independent native comparison/execution contexts.
pub fn quote_transition(
    reserves: [&Amount; 2],
    source: &V2SwapState,
    input: &Amount,
    zero_for_one: bool,
    execution_timestamp: u64,
) -> Result<Transition> {
    source.validate()?;
    reserves_valid(reserves)?;
    let trade = fixed::quote(
        reserves.map(fixed::word),
        source,
        input,
        zero_for_one,
        execution_timestamp,
        Kind::ExactIn,
    )?;
    Ok(transition(
        source,
        trade.reserves,
        trade.balances,
        trade.inputs,
        trade.outputs,
        execution_timestamp as u32,
    ))
}

fn swap_state(pool: &Pool) -> Result<&V2SwapState> {
    pool.v2
        .as_ref()
        .and_then(|v| v.swap.as_ref())
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))
}

fn pool_trade(
    pool: &Pool,
    requested: &Amount,
    zero_for_one: bool,
    execution_timestamp: Option<u64>,
    kind: Kind,
) -> Result<(fixed::Trade, u32)> {
    pool.validate()?;
    if pool.protocol != PROFILE && !pool.has_pancake_v2_swap() {
        return Err(err("V2_SWAP_PROFILE_MISMATCH"));
    }
    let source = swap_state(pool)?;
    let execution = execution_timestamp.unwrap_or(source.bank_unix_timestamp);
    // Pool::validate already checked this immutable source and both reserve widths.
    let trade = fixed::quote(
        [&pool.reserve0, &pool.reserve1].map(fixed::word),
        source,
        requested,
        zero_for_one,
        execution,
        kind,
    )?;
    // Only widths can change in Pool::validate, covered by uint112 settlement and uint256 wrapping.
    Ok((trade, execution as u32))
}

fn full_swap(
    pool: &Pool,
    requested: &Amount,
    zero_for_one: bool,
    execution_timestamp: Option<u64>,
    kind: Kind,
) -> Result<Swap> {
    let (trade, timestamp) = pool_trade(pool, requested, zero_for_one, execution_timestamp, kind)?;
    let mut next_pool = pool.clone();
    let next = &mut *next_pool;
    fixed::assign(&mut next.reserve0, trade.balances[0]);
    fixed::assign(&mut next.reserve1, trade.balances[1]);
    let state = next
        .v2
        .as_mut()
        .and_then(|v| v.swap.as_mut())
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
    write_state(state, trade.reserves, trade.balances, timestamp);
    let answer = fixed::amount(trade.answer);
    let (consumed_in, amount_out) = match kind {
        Kind::ExactIn => (requested.clone(), answer),
        Kind::ExactOut => (answer, requested.clone()),
    };
    Ok(Swap {
        amount_out,
        consumed_in,
        remaining_in: Amount::zero(),
        next_pool,
    })
}

pub fn quote_exact_in(pool: &Pool, input: &Amount, zero_for_one: bool) -> Result<Swap> {
    memo::settle(pool, input, zero_for_one, Kind::ExactIn, || {
        full_swap(pool, input, zero_for_one, None, Kind::ExactIn)
    })
}

/// Bank-clock output for a trial hop without materializing a post-swap pool.
pub fn quote_exact_in_amount(pool: &Pool, input: &Amount, zero_for_one: bool) -> Result<Amount> {
    memo::settle_amount(pool, input, zero_for_one, Kind::ExactIn, || {
        let (trade, _) = pool_trade(pool, input, zero_for_one, None, Kind::ExactIn)?;
        Ok(fixed::amount(trade.answer))
    })
}

pub(crate) fn quote_bank_exact_out(
    pool: &Pool,
    output: &Amount,
    zero_for_one: bool,
) -> Result<Swap> {
    let execution = swap_state(pool)?.bank_unix_timestamp;
    memo::settle(pool, output, zero_for_one, Kind::ExactOut, || {
        quote_exact_out(pool, output, zero_for_one, execution)
    })
}

/// Bank-clock input for a trial hop, with the same checks as quote_bank_exact_out.
pub fn quote_exact_out_amount(pool: &Pool, output: &Amount, zero_for_one: bool) -> Result<Amount> {
    let execution = swap_state(pool)?.bank_unix_timestamp;
    memo::settle_amount(pool, output, zero_for_one, Kind::ExactOut, || {
        let (trade, _) = pool_trade(pool, output, zero_for_one, Some(execution), Kind::ExactOut)?;
        Ok(fixed::amount(trade.answer))
    })
}

pub fn quote_exact_in_at(
    pool: &Pool,
    input: &Amount,
    zero_for_one: bool,
    execution_timestamp: u64,
) -> Result<Swap> {
    full_swap(pool, input, zero_for_one, Some(execution_timestamp), Kind::ExactIn)
}

/// Original Router getAmountIn followed by full standard-token Pair settlement.
/// The explicit execution clock keeps cumulative price state correct when a
/// later swap uses the same captured bank.
pub fn quote_exact_out(
    pool: &Pool,
    output: &Amount,
    zero_for_one: bool,
    execution_timestamp: u64,
) -> Result<Swap> {
    full_swap(pool, output, zero_for_one, Some(execution_timestamp), Kind::ExactOut)
}
