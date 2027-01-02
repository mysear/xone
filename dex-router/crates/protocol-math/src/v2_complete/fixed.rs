//! Pair arithmetic after source and reserve width validation.
use super::{memo::Kind, Amount, Result, V2SwapState};
use ruint::aliases::U256;
use xone_domain::err;

const OVERFLOW: &str = "V2_SWAP_UINT256_OVERFLOW";
const UNDERFLOW: &str = "V2_SWAP_UINT256_UNDERFLOW";

// The caller has checked the width. Borrow digits to avoid a temporary Vec.
pub(super) fn word(value: &Amount) -> U256 {
    debug_assert!(value.0.bits() <= 256);
    let mut limbs = [0; 4];
    for (dst, src) in limbs.iter_mut().zip(value.0.iter_u64_digits()) {
        *dst = src;
    }
    U256::from_limbs(limbs)
}

pub(super) fn pair(values: [&Amount; 2]) -> Result<[U256; 2]> {
    if values.iter().any(|v| v.0.bits() > 256) {
        return Err(err(OVERFLOW));
    }
    Ok(values.map(word))
}

// Successful inputs and outputs are bounded by the new and old uint112 reserves.
pub(super) fn amount(value: U256) -> Amount {
    Amount(value.to::<u128>().into())
}

pub(super) fn assign(dst: &mut Amount, value: U256) {
    let mut digits = [0; 8];
    for (chunk, limb) in digits.chunks_exact_mut(2).zip(value.as_limbs()) {
        chunk[0] = *limb as u32;
        chunk[1] = (limb >> 32) as u32;
    }
    dst.0.assign_from_slice(&digits[..value.bit_len().div_ceil(32)]);
}

fn mul(a: U256, b: U256) -> Result<U256> {
    a.checked_mul(b).ok_or_else(|| err(OVERFLOW))
}

fn sub(a: U256, b: U256) -> Result<U256> {
    a.checked_sub(b).ok_or_else(|| err(UNDERFLOW))
}

pub(super) fn check_clock(source: &V2SwapState, execution: u64) -> Result<()> {
    if execution < source.bank_unix_timestamp || execution.checked_mul(1000).is_none() {
        return Err(err("V2_SWAP_EXECUTION_TIME"));
    }
    Ok(())
}

pub(super) fn swap_inputs(
    [r0, r1]: [U256; 2],
    [out0, out1]: [U256; 2],
    [b0, b1]: [U256; 2],
    (fee, scale): (u32, u32),
) -> Result<[U256; 2]> {
    if out0.is_zero() && out1.is_zero() {
        return Err(err("V2_SWAP_OUTPUT_REQUIRED"));
    }
    if out0 >= r0 || out1 >= r1 {
        return Err(err("V2_SWAP_INSUFFICIENT_LIQUIDITY"));
    }
    let in0 = b0.saturating_sub(r0 - out0);
    let in1 = b1.saturating_sub(r1 - out1);
    if in0.is_zero() && in1.is_zero() {
        return Err(err("V2_SWAP_INPUT_REQUIRED"));
    }
    let fee = U256::from(fee);
    let scale = U256::from(scale);
    let adjusted0 = sub(mul(b0, scale)?, mul(in0, fee)?)?;
    let adjusted1 = sub(mul(b1, scale)?, mul(in1, fee)?)?;
    // Both scale factors are positive, so an intermediate overflow cannot shrink.
    let target = mul(mul(mul(r0, r1)?, scale)?, scale)?;
    if mul(adjusted0, adjusted1)? < target {
        return Err(err("V2_SWAP_INVARIANT"));
    }
    // _update checks uint112 capacity only after the adjusted-balance K check.
    if b0.bit_len() > 112 || b1.bit_len() > 112 {
        return Err(err("V2_SWAP_RESERVE_OVERFLOW"));
    }
    Ok([in0, in1])
}

pub(super) fn update_price_accumulators(state: &mut V2SwapState, [r0, r1]: [U256; 2], time: u32) {
    let elapsed = time.wrapping_sub(state.block_timestamp_last);
    if elapsed != 0 && !r0.is_zero() && !r1.is_zero() {
        // UQ112x112 times uint32 fits uint256. Only the cumulative sum wraps.
        let accumulate = |dst: &mut Amount, numerator: U256, denominator: U256| {
            let delta = ((numerator << 112usize) / denominator) * U256::from(elapsed);
            assign(dst, word(dst).wrapping_add(delta));
        };
        accumulate(&mut state.price0_cumulative_last, r1, r0);
        accumulate(&mut state.price1_cumulative_last, r0, r1);
    }
    state.block_timestamp_last = time;
}

pub(super) struct Trade {
    pub reserves: [U256; 2],
    pub balances: [U256; 2],
    pub inputs: [U256; 2],
    pub outputs: [U256; 2],
    pub answer: U256,
}

pub(super) fn quote(
    reserves: [U256; 2],
    source: &V2SwapState,
    requested: &Amount,
    zero_for_one: bool,
    execution: u64,
    kind: Kind,
) -> Result<Trade> {
    let (rin, rout) = if zero_for_one {
        (reserves[0], reserves[1])
    } else {
        (reserves[1], reserves[0])
    };
    let (fee, scale) = source.swap_fee()?;
    let factor = U256::from(scale - fee);
    let unit = U256::from(scale);
    let raw0 = word(&source.raw_balance0);
    let raw1 = word(&source.raw_balance1);
    let (answer, output, balances) = match kind {
        Kind::ExactIn => {
            if requested.0.bits() == 0 {
                return Err(err("V2_SWAP_INPUT_REQUIRED"));
            }
            if requested.0.bits() > 256 {
                return Err(err(OVERFLOW));
            }
            if rin.is_zero() || rout.is_zero() {
                return Err(err("V2_SWAP_INSUFFICIENT_LIQUIDITY"));
            }
            let input = word(requested);
            let weighted = mul(input, factor)?;
            let numerator = mul(weighted, rout)?;
            let denominator = mul(rin, unit)?
                .checked_add(weighted)
                .ok_or_else(|| err(OVERFLOW))?;
            let output = numerator / denominator;
            let add = |raw: U256| raw.checked_add(input).ok_or_else(|| err(OVERFLOW));
            let balances = if zero_for_one {
                [add(raw0)?, sub(raw1, output)?]
            } else {
                [sub(raw0, output)?, add(raw1)?]
            };
            (output, output, balances)
        }
        Kind::ExactOut => {
            if requested.0.bits() == 0 {
                return Err(err("EXACT_OUT_ZERO_OUTPUT"));
            }
            if requested.0.bits() > 256 {
                return Err(err("EXACT_OUT_AMOUNT_WIDTH"));
            }
            let output = word(requested);
            if rin.is_zero() || output >= rout {
                return Err(err("EXACT_OUT_LIQUIDITY_BOUND"));
            }
            let overflow = || err("EXACT_OUT_UINT256_OVERFLOW");
            let numerator = rin
                .checked_mul(output)
                .and_then(|n| n.checked_mul(unit))
                .ok_or_else(overflow)?;
            let denominator = (rout - output).checked_mul(factor).ok_or_else(overflow)?;
            let input = (numerator / denominator)
                .checked_add(U256::ONE)
                .ok_or_else(|| err("AMOUNT_OVERFLOW"))?;
            // ExactOut checks outgoing balance before the incoming addition on either side.
            let add = |raw: U256| raw.checked_add(input).ok_or_else(|| err("AMOUNT_OVERFLOW"));
            let balances = if zero_for_one {
                let after = sub(raw1, output)?;
                [add(raw0)?, after]
            } else {
                [sub(raw0, output)?, add(raw1)?]
            };
            (input, output, balances)
        }
    };
    let outputs = if zero_for_one {
        [U256::ZERO, output]
    } else {
        [output, U256::ZERO]
    };
    check_clock(source, execution)?;
    let inputs = swap_inputs(reserves, outputs, balances, (fee, scale))?;
    Ok(Trade {
        reserves,
        balances,
        inputs,
        outputs,
        answer,
    })
}
