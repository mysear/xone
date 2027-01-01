//! Original Uniswap and Pancake V2 router amounts and Pair.swap settlement.
//! Source-bank metadata is immutable. Explicit-clock transitions are derived
//! contract writes, not a new canonical bank; routing uses one current-bank clock.
use crate::Swap;
use num_bigint::BigUint;
use num_traits::{One, Zero};
use xone_domain::{
    err,
    v2_swap::{V2SwapState, PROFILE},
    Amount, Pool, Result,
};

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
fn checked(value: BigUint) -> Result<BigUint> {
    if value.bits() > 256 {
        return Err(err("V2_SWAP_UINT256_OVERFLOW"));
    }
    Ok(value)
}
fn mul(a: &BigUint, b: &BigUint) -> Result<BigUint> {
    checked(a * b)
}
fn add(a: &BigUint, b: &BigUint) -> Result<BigUint> {
    checked(a + b)
}
fn sub(a: &BigUint, b: &BigUint) -> Result<BigUint> {
    if b > a {
        return Err(err("V2_SWAP_UINT256_UNDERFLOW"));
    }
    Ok(a - b)
}
fn reserves_valid(reserves: [&Amount; 2]) -> Result<()> {
    if reserves.iter().any(|r| r.0.bits() > 112) {
        return Err(err("V2_SWAP_RESERVE_WIDTH"));
    }
    Ok(())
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
    settle_validated(
        reserves,
        source,
        outputs,
        balances_after,
        execution_timestamp,
        source.swap_fee()?,
    )
}

/// The caller has validated this immutable source and reserve widths and
/// obtained the fee from this source. Clock and balance checks still apply.
fn settle_validated(
    reserves: [&Amount; 2],
    source: &V2SwapState,
    outputs: [&Amount; 2],
    balances_after: [&Amount; 2],
    execution_timestamp: u64,
    fee: (u32, u32),
) -> Result<Transition> {
    if execution_timestamp < source.bank_unix_timestamp
        || execution_timestamp.checked_mul(1000).is_none()
    {
        return Err(err("V2_SWAP_EXECUTION_TIME"));
    }
    let [amount0_in, amount1_in] = swap_inputs(reserves, outputs, balances_after, fee)?;
    let mut next = source.clone();
    next.raw_balance0.0.clone_from(&balances_after[0].0);
    next.raw_balance1.0.clone_from(&balances_after[1].0);
    update_price_accumulators(&mut next, reserves, execution_timestamp as u32);
    Ok(Transition {
        reserve0: balances_after[0].clone(),
        reserve1: balances_after[1].clone(),
        state: next,
        amount0_in,
        amount1_in,
        amount0_out: outputs[0].clone(),
        amount1_out: outputs[1].clone(),
    })
}

fn swap_inputs(
    reserves: [&Amount; 2],
    outputs: [&Amount; 2],
    balances_after: [&Amount; 2],
    (fee, scale): (u32, u32),
) -> Result<[Amount; 2]> {
    for value in outputs.iter().chain(balances_after.iter()) {
        if value.0.bits() > 256 {
            return Err(err("V2_SWAP_UINT256_OVERFLOW"));
        }
    }
    if outputs[0].0.is_zero() && outputs[1].0.is_zero() {
        return Err(err("V2_SWAP_OUTPUT_REQUIRED"));
    }
    if outputs[0].0 >= reserves[0].0 || outputs[1].0 >= reserves[1].0 {
        return Err(err("V2_SWAP_INSUFFICIENT_LIQUIDITY"));
    }
    let expected0 = &reserves[0].0 - &outputs[0].0;
    let expected1 = &reserves[1].0 - &outputs[1].0;
    let incoming0 = if balances_after[0].0 > expected0 {
        &balances_after[0].0 - &expected0
    } else {
        BigUint::zero()
    };
    let incoming1 = if balances_after[1].0 > expected1 {
        &balances_after[1].0 - &expected1
    } else {
        BigUint::zero()
    };
    if incoming0.is_zero() && incoming1.is_zero() {
        return Err(err("V2_SWAP_INPUT_REQUIRED"));
    }
    let adjusted0 = sub(&checked(&balances_after[0].0 * scale)?, &checked(&incoming0 * fee)?)?;
    let adjusted1 = sub(&checked(&balances_after[1].0 * scale)?, &checked(&incoming1 * fee)?)?;
    let target = checked(mul(&reserves[0].0, &reserves[1].0)? * scale * scale)?;
    if mul(&adjusted0, &adjusted1)? < target {
        return Err(err("V2_SWAP_INVARIANT"));
    }
    // _update checks uint112 capacity only after the adjusted-balance K check.
    if balances_after.iter().any(|b| b.0.bits() > 112) {
        return Err(err("V2_SWAP_RESERVE_OVERFLOW"));
    }
    Ok([Amount(incoming0), Amount(incoming1)])
}

fn update_price_accumulators(state: &mut V2SwapState, reserves: [&Amount; 2], timestamp: u32) {
    let elapsed = timestamp.wrapping_sub(state.block_timestamp_last);
    if elapsed != 0 && !reserves[0].0.is_zero() && !reserves[1].0.is_zero() {
        let price0 = &mut state.price0_cumulative_last.0;
        let price1 = &mut state.price1_cumulative_last.0;
        *price0 += ((&reserves[1].0 << 112usize) / &reserves[0].0) * elapsed;
        *price1 += ((&reserves[0].0 << 112usize) / &reserves[1].0) * elapsed;
        if price0.bits() > 256 || price1.bits() > 256 {
            let modulus = BigUint::one() << 256usize;
            *price0 %= &modulus;
            *price1 %= &modulus;
        }
    }
    state.block_timestamp_last = timestamp;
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
    transition_validated(reserves, source, input, zero_for_one, execution_timestamp)
}

/// Requires the same source and reserve width checks as quote_transition.
/// For complete V2 pools, Pool::validate performs both in validate_v2_complete.
fn transition_validated(
    reserves: [&Amount; 2],
    source: &V2SwapState,
    input: &Amount,
    zero_for_one: bool,
    execution_timestamp: u64,
) -> Result<Transition> {
    if input.0.is_zero() {
        return Err(err("V2_SWAP_INPUT_REQUIRED"));
    }
    if input.0.bits() > 256 {
        return Err(err("V2_SWAP_UINT256_OVERFLOW"));
    }
    if reserves.iter().any(|r| r.0.is_zero()) {
        return Err(err("V2_SWAP_INSUFFICIENT_LIQUIDITY"));
    }
    let (rin, rout) = if zero_for_one {
        (reserves[0], reserves[1])
    } else {
        (reserves[1], reserves[0])
    };
    let (fee, scale) = source.swap_fee()?;
    let weighted = checked(&input.0 * (scale - fee))?;
    let numerator = mul(&weighted, &rout.0)?;
    let denominator = checked(checked(&rin.0 * scale)? + weighted)?;
    let output = Amount(numerator / denominator);
    let zero = Amount::zero();
    let (out0, out1, balance0, balance1) = if zero_for_one {
        (
            &zero,
            &output,
            Amount(add(&source.raw_balance0.0, &input.0)?),
            Amount(sub(&source.raw_balance1.0, &output.0)?),
        )
    } else {
        (
            &output,
            &zero,
            Amount(sub(&source.raw_balance0.0, &output.0)?),
            Amount(add(&source.raw_balance1.0, &input.0)?),
        )
    };
    settle_validated(
        reserves,
        source,
        [out0, out1],
        [&balance0, &balance1],
        execution_timestamp,
        (fee, scale),
    )
}
pub fn quote_exact_in(pool: &Pool, input: &Amount, zero_for_one: bool) -> Result<Swap> {
    memo::settle(pool, input, zero_for_one, memo::Kind::ExactIn, || {
        quote_exact_in_with_clock(pool, input, zero_for_one, None)
    })
}

pub(crate) fn quote_bank_exact_out(
    pool: &Pool,
    output: &Amount,
    zero_for_one: bool,
) -> Result<Swap> {
    let source = pool
        .v2
        .as_ref()
        .and_then(|s| s.swap.as_ref())
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
    memo::settle(pool, output, zero_for_one, memo::Kind::ExactOut, || {
        quote_exact_out(pool, output, zero_for_one, source.bank_unix_timestamp)
    })
}

pub fn quote_exact_in_at(
    pool: &Pool,
    input: &Amount,
    zero_for_one: bool,
    execution_timestamp: u64,
) -> Result<Swap> {
    quote_exact_in_with_clock(pool, input, zero_for_one, Some(execution_timestamp))
}

fn quote_exact_in_with_clock(
    pool: &Pool,
    input: &Amount,
    zero_for_one: bool,
    execution_timestamp: Option<u64>,
) -> Result<Swap> {
    pool.validate()?;
    if pool.protocol != PROFILE && !pool.has_pancake_v2_swap() {
        return Err(err("V2_SWAP_PROFILE_MISMATCH"));
    }
    let source = pool
        .v2
        .as_ref()
        .and_then(|v| v.swap.as_ref())
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
    let t = transition_validated(
        [&pool.reserve0, &pool.reserve1],
        source,
        input,
        zero_for_one,
        execution_timestamp.unwrap_or(source.bank_unix_timestamp),
    )?;
    let output = if zero_for_one {
        t.amount1_out
    } else {
        t.amount0_out
    };
    let mut next = pool.clone();
    next.reserve0 = t.reserve0;
    next.reserve1 = t.reserve1;
    next.v2
        .as_mut()
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?
        .swap = Some(t.state);
    next.validate()?;
    Ok(Swap {
        amount_out: output,
        consumed_in: input.clone(),
        remaining_in: Amount::zero(),
        next_pool: next,
    })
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
    pool.validate()?;
    if pool.protocol != PROFILE && !pool.has_pancake_v2_swap() {
        return Err(err("V2_SWAP_PROFILE_MISMATCH"));
    }
    let source = pool
        .v2
        .as_ref()
        .and_then(|v| v.swap.as_ref())
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
    if output.0.is_zero() {
        return Err(err("EXACT_OUT_ZERO_OUTPUT"));
    }
    if output.0.bits() > 256 {
        return Err(err("EXACT_OUT_AMOUNT_WIDTH"));
    }
    let (reserve_in, reserve_out) = if zero_for_one {
        (&pool.reserve0, &pool.reserve1)
    } else {
        (&pool.reserve1, &pool.reserve0)
    };
    if reserve_in.0.is_zero() || output.0 >= reserve_out.0 {
        return Err(err("EXACT_OUT_LIQUIDITY_BOUND"));
    }
    let (fee, scale) = source.swap_fee()?;
    let numerator = &reserve_in.0 * &output.0 * scale;
    let denominator = (&reserve_out.0 - &output.0) * (scale - fee);
    if numerator.bits() > 256 || denominator.bits() > 256 {
        return Err(err("EXACT_OUT_UINT256_OVERFLOW"));
    }
    let amount_in = Amount::checked(numerator / denominator + 1u32)?;
    let none = Amount::zero();
    let (out0, out1, balance0, balance1) = if zero_for_one {
        if source.raw_balance1.0 < output.0 {
            return Err(err("V2_SWAP_UINT256_UNDERFLOW"));
        }
        (
            &none,
            output,
            Amount::checked(&source.raw_balance0.0 + &amount_in.0)?,
            Amount::checked(&source.raw_balance1.0 - &output.0)?,
        )
    } else {
        if source.raw_balance0.0 < output.0 {
            return Err(err("V2_SWAP_UINT256_UNDERFLOW"));
        }
        (
            output,
            &none,
            Amount::checked(&source.raw_balance0.0 - &output.0)?,
            Amount::checked(&source.raw_balance1.0 + &amount_in.0)?,
        )
    };
    let settled = settle_validated(
        [&pool.reserve0, &pool.reserve1],
        source,
        [out0, out1],
        [&balance0, &balance1],
        execution_timestamp,
        (fee, scale),
    )?;
    let mut next_pool = pool.clone();
    next_pool.reserve0 = settled.reserve0;
    next_pool.reserve1 = settled.reserve1;
    next_pool
        .v2
        .as_mut()
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?
        .swap = Some(settled.state);
    next_pool.validate()?;
    Ok(Swap {
        amount_out: output.clone(),
        consumed_in: amount_in,
        remaining_in: Amount::zero(),
        next_pool,
    })
}
