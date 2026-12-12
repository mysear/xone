use crate::{exact_out::ExactOutSwap, Swap};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use xone_domain::{err, Amount, Pool, Result};

pub const VOLATILE_PROFILE: &str = "aerodrome-v2-volatile";
pub const STABLE_PROFILE: &str = "aerodrome-v2-stable";
pub const VELODROME_VOLATILE_PROFILE: &str = "velodrome-v2-volatile";
pub const VELODROME_STABLE_PROFILE: &str = "velodrome-v2-stable";
pub const ACTUAL_OUTPUT_CAPACITY_LIMIT: &str = "AERO_ACTUAL_OUTPUT_CAPACITY_LIMIT";
const UINT256_OVERFLOW: &str = "AERO_UINT256_OVERFLOW";
const WAD: u64 = 1_000_000_000_000_000_000;

pub fn is_stable_profile(protocol: &str) -> bool {
    matches!(protocol, STABLE_PROFILE | VELODROME_STABLE_PROFILE)
}

pub fn supports_exact_out(protocol: &str) -> bool {
    matches!(protocol, VOLATILE_PROFILE | VELODROME_VOLATILE_PROFILE) || is_stable_profile(protocol)
}

#[derive(Debug)]
pub struct AeroQuote {
    pub amount_out: BigUint,
    pub next_balances: [BigUint; 2],
}
fn checked(n: BigUint) -> Result<BigUint> {
    if n.bits() > 256 {
        return Err(err(UINT256_OVERFLOW));
    }
    Ok(n)
}
fn mul(a: &BigUint, b: &BigUint) -> Result<BigUint> {
    checked(a * b)
}
fn add(a: &BigUint, b: &BigUint) -> Result<BigUint> {
    checked(a + b)
}
fn sub(a: &BigUint, b: &BigUint) -> Result<BigUint> {
    if a < b {
        return Err(err("AERO_UINT256_UNDERFLOW"));
    }
    Ok(a - b)
}
fn div(a: BigUint, b: &BigUint) -> Result<BigUint> {
    if b.is_zero() {
        return Err(err("AERO_DIVISION_BY_ZERO"));
    }
    Ok(a / b)
}
fn f(x: &BigUint, y: &BigUint) -> Result<BigUint> {
    let e = BigUint::from(10u8).pow(18);
    let a = div(mul(x, y)?, &e)?;
    let b = add(&div(mul(x, x)?, &e)?, &div(mul(y, y)?, &e)?)?;
    div(mul(&a, &b)?, &e)
}
fn derivative(x: &BigUint, y: &BigUint) -> Result<BigUint> {
    let e = BigUint::from(10u8).pow(18);
    let first = div(
        mul(&mul(&BigUint::from(3u8), x)?, &div(mul(y, y)?, &e)?)?,
        &e,
    )?;
    let second = div(mul(&div(mul(x, x)?, &e)?, x)?, &e)?;
    add(&first, &second)
}
fn k_raw(x: &BigUint, y: &BigUint, dec: [&BigUint; 2]) -> Result<BigUint> {
    let e = BigUint::from(10u8).pow(18);
    f(&div(mul(x, &e)?, dec[0])?, &div(mul(y, &e)?, dec[1])?)
}
fn get_y(
    x: &BigUint,
    target: &BigUint,
    mut y: BigUint,
    dec: [&BigUint; 2],
    velodrome: bool,
) -> Result<BigUint> {
    let e = BigUint::from(10u8).pow(18);
    for _ in 0..255 {
        let value = f(x, &y)?;
        if value < *target {
            let mut dy = div(mul(&sub(target, &value)?, &e)?, &derivative(x, &y)?)?;
            if dy.is_zero() {
                let yp = add(&y, &BigUint::one())?;
                // Velodrome b3065d8b checks already-normalized balances
                // with _f. Aerodrome 1ba30815 calls _k and scales again.
                let next = if velodrome {
                    f(x, &yp)?
                } else {
                    k_raw(x, &yp, dec)?
                };
                if next > *target {
                    return Ok(yp);
                }
                dy = BigUint::one();
            }
            y = add(&y, &dy)?;
        } else {
            let mut dy = div(mul(&sub(&value, target)?, &e)?, &derivative(x, &y)?)?;
            if dy.is_zero() {
                if value == *target || f(x, &sub(&y, &BigUint::one())?)? < *target {
                    return Ok(y);
                }
                dy = BigUint::one();
            }
            y = sub(&y, &dy)?;
        }
    }
    Err(err("AERO_STABLE_DID_NOT_CONVERGE"))
}
pub fn quote_exact_in(
    balances: [&BigUint; 2],
    decimals: [&BigUint; 2],
    fee: u64,
    input: &BigUint,
    zero: bool,
    stable: bool,
) -> Result<AeroQuote> {
    quote_model(balances, decimals, fee, input, zero, stable, false, None)
}

pub(crate) fn quote_volatile_exact_out(
    reserve_in: &BigUint,
    reserve_out: &BigUint,
    fee: u64,
    output: &BigUint,
) -> Result<(BigUint, BigUint, BigUint)> {
    if fee > 300 || reserve_in.is_zero() || output.is_zero() || output >= reserve_out {
        return Err(err("AERO_INPUT_PARAMETERS"));
    }
    let next_out = reserve_out - output;
    let required_effective = (reserve_in * output + &next_out - 1u8) / &next_out;
    // After the contract rounds the fee down, effective = ceil(gross * (10000 - fee) / 10000).
    let gross = (&required_effective - 1u8) * 10000u64 / (10000 - fee) + 1u8;
    let gross = checked(gross)?;
    add(reserve_in, &gross)?;
    let fee_amount = mul(&gross, &BigUint::from(fee))? / 10000u64;
    let next_in = add(reserve_in, &(&gross - fee_amount))?;
    if mul(&next_in, &next_out)? < mul(reserve_in, reserve_out)? {
        return Err(err("AERO_POST_SWAP_INVARIANT"));
    }
    Ok((gross, next_in, next_out))
}

pub(crate) fn quote_stable_exact_out(
    reserves: [&BigUint; 2],
    decimals: [&BigUint; 2],
    fee: u64,
    output: &BigUint,
) -> Result<(BigUint, BigUint, BigUint)> {
    let [reserve_in, reserve_out] = reserves;
    if fee > 300 || reserve_in.is_zero() || output.is_zero() || output >= reserve_out {
        return Err(err("AERO_INPUT_PARAMETERS"));
    }
    let before = k_raw(reserve_in, reserve_out, decimals)?;
    if before.is_zero() {
        return Err(err("INSUFFICIENT_OUTPUT"));
    }
    let next_out = reserve_out - output;
    let fee = BigUint::from(fee);
    let max_uint256 = (BigUint::one() << 256usize) - 1u8;
    let mut limit = &max_uint256 - reserve_in;
    if !fee.is_zero() {
        limit = limit.min(&max_uint256 / &fee);
    }
    if limit.is_zero() {
        return Err(err("INSUFFICIENT_OUTPUT"));
    }

    // Pool.swap settles the requested output against _k after charging the
    // floored fee. For fixed output this invariant is monotone in gross input.
    let next_in = |gross: &BigUint| reserve_in + (gross - gross * &fee / 10_000u64);
    let reaches_target = |gross: &BigUint| -> Result<bool> {
        match k_raw(&next_in(gross), &next_out, decimals) {
            Ok(k) => Ok(k >= before),
            // An overflowing upper bound can still enclose a valid solution.
            // The final candidate must pass the checked contract arithmetic.
            Err(error) if error.0 == UINT256_OVERFLOW => Ok(true),
            Err(error) => Err(error),
        }
    };
    let mut low = BigUint::zero();
    let mut high = ((reserve_in * output + reserve_out - 1u8) / reserve_out).min(limit.clone());
    while !reaches_target(&high)? {
        if high == limit {
            return Err(err("INSUFFICIENT_OUTPUT"));
        }
        low = high;
        high = (&low << 1usize).min(limit.clone());
    }
    while &high - &low > BigUint::one() {
        let mid = (&low + &high) >> 1usize;
        if reaches_target(&mid)? {
            high = mid;
        } else {
            low = mid;
        }
    }
    let next_in = next_in(&high);
    if k_raw(&next_in, &next_out, decimals)? < before {
        return Err(err("AERO_POST_SWAP_INVARIANT"));
    }
    Ok((high, next_in, next_out))
}

/// Pinned Velodrome b3065d8b semantics, including its normalized rounding check.
pub fn quote_exact_in_velodrome(
    balances: [&BigUint; 2],
    decimals: [&BigUint; 2],
    fee: u64,
    input: &BigUint,
    zero: bool,
    stable: bool,
) -> Result<AeroQuote> {
    quote_model(balances, decimals, fee, input, zero, stable, true, None)
}
#[allow(clippy::too_many_arguments)]
fn quote_model(
    balances: [&BigUint; 2],
    decimals: [&BigUint; 2],
    fee: u64,
    input: &BigUint,
    zero: bool,
    stable: bool,
    velodrome: bool,
    raw_balances: Option<[&BigUint; 2]>,
) -> Result<AeroQuote> {
    if fee > 300
        || input.is_zero()
        || balances.iter().any(|b| b.is_zero())
        || decimals.iter().any(|d| d.is_zero() || d.bits() > 60)
    {
        return Err(err("AERO_INPUT_PARAMETERS"));
    }
    for n in [balances[0], balances[1], input] {
        checked(n.clone())?;
    }
    let fee_amount = mul(input, &BigUint::from(fee))? / BigUint::from(10000u64);
    let effective = sub(input, &fee_amount)?;
    let (i, j) = if zero { (0, 1) } else { (1, 0) };
    let amount_out = if !stable {
        div(
            mul(&effective, balances[j])?,
            &add(balances[i], &effective)?,
        )?
    } else {
        let e = BigUint::from(10u8).pow(18);
        let target = k_raw(balances[0], balances[1], decimals)?;
        let x = div(mul(balances[i], &e)?, decimals[i])?;
        let y = div(mul(balances[j], &e)?, decimals[j])?;
        let dx = div(mul(&effective, &e)?, decimals[i])?;
        let next = get_y(&add(&x, &dx)?, &target, y.clone(), decimals, velodrome)?;
        div(mul(&sub(&y, &next)?, decimals[j])?, &e)?
    };
    if amount_out.is_zero() || amount_out >= *balances[j] {
        return Err(err("INSUFFICIENT_OUTPUT"));
    }
    let next_balances = if let Some(raw) = raw_balances {
        let fee = BigUint::from(fee);
        if amount_out > *raw[j] {
            return Err(err(ACTUAL_OUTPUT_CAPACITY_LIMIT));
        }
        let after_input = add(raw[i], input)?;
        let after_output = sub(raw[j], &amount_out)?;
        let (next_in, input_inferred) = settle_side(&after_input, balances[i], &fee)?;
        let (next_out, output_side_input_inferred) =
            settle_side(&after_output, &sub(balances[j], &amount_out)?, &fee)?;
        if !input_inferred && !output_side_input_inferred {
            return Err(err("AERO_INSUFFICIENT_INPUT"));
        }
        if zero {
            [next_in, next_out]
        } else {
            [next_out, next_in]
        }
    } else {
        let mut next = [balances[0].clone(), balances[1].clone()];
        next[i] = add(balances[i], &effective)?;
        next[j] = sub(balances[j], &amount_out)?;
        next
    };
    // Pool.swap checks the post-transfer invariant, not only its public quote.
    let before = if stable {
        k_raw(balances[0], balances[1], decimals)?
    } else {
        mul(balances[0], balances[1])?
    };
    let after = if stable {
        k_raw(&next_balances[0], &next_balances[1], decimals)?
    } else {
        mul(&next_balances[0], &next_balances[1])?
    };
    if after < before {
        return Err(err("AERO_POST_SWAP_INVARIANT"));
    }
    Ok(AeroQuote {
        amount_out,
        next_balances,
    })
}

fn settle_side(
    balance: &BigUint,
    reserve_after_output: &BigUint,
    fee: &BigUint,
) -> Result<(BigUint, bool)> {
    if balance <= reserve_after_output {
        return Ok((balance.clone(), false));
    }
    let inferred = balance - reserve_after_output;
    let fee_amount = settlement_fee(&inferred, fee)?;
    Ok((sub(balance, &fee_amount)?, true))
}

fn settlement_fee(inferred: &BigUint, fee: &BigUint) -> Result<BigUint> {
    let fee_amount = mul(inferred, fee)? / 10_000u64;
    // _update0/1 multiply the transferred fee by 1e18 for the LP index.
    mul(&fee_amount, &BigUint::from(WAD))?;
    Ok(fee_amount)
}

/// The Pair takes a specified output; it does not use the Router's getAmountOut.
/// Work in input/output order so the fixed output-side fee is settled once.
fn quote_actual_exact_out(
    reserves: [&BigUint; 2],
    raw: [&BigUint; 2],
    decimals: [&BigUint; 2],
    fee: u64,
    output: &BigUint,
    stable: bool,
) -> Result<(BigUint, BigUint, BigUint)> {
    let [reserve_in, reserve_out] = reserves;
    let [raw_in, raw_out] = raw;
    if fee > 300 || reserve_in.is_zero() || output.is_zero() {
        return Err(err("AERO_INPUT_PARAMETERS"));
    }
    if output >= reserve_out || output >= raw_out {
        return Err(err(ACTUAL_OUTPUT_CAPACITY_LIMIT));
    }
    let invariant = |a: &BigUint, b: &BigUint| {
        if stable {
            k_raw(a, b, decimals)
        } else {
            mul(a, b)
        }
    };
    let before = invariant(reserve_in, reserve_out)?;
    if before.is_zero() {
        return Err(err("INSUFFICIENT_OUTPUT"));
    }

    let fee = BigUint::from(fee);
    let (next_out, output_side_input_inferred) =
        settle_side(&(raw_out - output), &(reserve_out - output), &fee)?;
    if next_out.is_zero() {
        return Err(err(ACTUAL_OUTPUT_CAPACITY_LIMIT));
    }
    let uint256_max = (BigUint::one() << 256usize) - 1u8;
    let mut limit = &uint256_max - raw_in;
    if !fee.is_zero() {
        // inferred_input = max(actual_input_balance - old_input_reserve, 0).
        // Cap the trial at the balance addition, fee product and LP index
        // numerator bounds. The floored fee must be at most MAX / 1e18.
        let fee_product_limit = (&uint256_max / WAD + 1u8) * 10_000u64 - 1u8;
        let fee_limit = fee_product_limit.min(uint256_max) / &fee + reserve_in;
        if fee_limit < *raw_in {
            return Err(err(UINT256_OVERFLOW));
        }
        limit = limit.min(fee_limit - raw_in);
    }
    if limit.is_zero() {
        return Err(err("INSUFFICIENT_OUTPUT"));
    }

    let next_input = |gross: &BigUint| settle_side(&add(raw_in, gross)?, reserve_in, &fee);
    let reaches_target = |gross: &BigUint| -> Result<bool> {
        crate::work_budget::check_math_deadline()?;
        let (next_in, input_inferred) = next_input(gross)?;
        if !input_inferred && !output_side_input_inferred {
            return Ok(false);
        }
        match invariant(&next_in, &next_out) {
            Ok(after) => Ok(after >= before),
            // Overflow in the monotone invariant can bound the search from
            // above. The selected input still has to pass the checked invariant.
            Err(error) if error.0 == UINT256_OVERFLOW => Ok(true),
            Err(error) => Err(error),
        }
    };
    // Require a positive nominal user payment even when donations alone could
    // satisfy the Pair invariant. Quote and route amounts never fund a zero leg.
    let mut low = BigUint::zero();
    let mut high = BigUint::one();
    while !reaches_target(&high)? {
        if high == limit {
            return Err(err(ACTUAL_OUTPUT_CAPACITY_LIMIT));
        }
        low = high;
        high = (&low << 1usize).min(limit.clone());
    }
    while &high - &low > BigUint::one() {
        let mid = (&low + &high) >> 1usize;
        if reaches_target(&mid)? {
            high = mid;
        } else {
            low = mid;
        }
    }
    let (next_in, input_inferred) = next_input(&high)?;
    if (!input_inferred && !output_side_input_inferred) || invariant(&next_in, &next_out)? < before
    {
        return Err(err("AERO_POST_SWAP_INVARIANT"));
    }
    Ok((high, next_in, next_out))
}

pub(crate) fn quote_pool_exact_in(pool: &Pool, input: &Amount, zero: bool) -> Result<Swap> {
    let state = pool
        .stable
        .as_ref()
        .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?;
    let quote = quote_model(
        [&pool.reserve0.0, &pool.reserve1.0],
        [&state.rate0.0, &state.rate1.0],
        pool.fee_numerator,
        &input.0,
        zero,
        is_stable_profile(&pool.protocol),
        matches!(
            pool.protocol.as_str(),
            VELODROME_VOLATILE_PROFILE | VELODROME_STABLE_PROFILE
        ),
        state.raw_balances().map(|[a, b]| [&a.0, &b.0]),
    )?;
    Ok(Swap {
        amount_out: Amount::checked(quote.amount_out)?,
        consumed_in: input.clone(),
        remaining_in: Amount::zero(),
        next_pool: next_pool(pool, quote.next_balances)?,
    })
}

pub(crate) fn quote_pool_exact_out(
    pool: &Pool,
    output: &Amount,
    zero: bool,
) -> Result<ExactOutSwap> {
    let state = pool
        .stable
        .as_ref()
        .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?;
    let (i, j) = if zero { (0, 1) } else { (1, 0) };
    let reserves = [&pool.reserve0.0, &pool.reserve1.0];
    let reserves = [reserves[i], reserves[j]];
    let scales = [&state.rate0.0, &state.rate1.0];
    let scales = [scales[i], scales[j]];
    let fee = pool.fee_numerator;
    let stable = is_stable_profile(&pool.protocol);
    let raw = state.raw_balances().map(|raw| [&raw[i].0, &raw[j].0]);
    if !output.0.is_zero() && raw.is_some_and(|raw| &output.0 >= reserves[1] || &output.0 >= raw[1])
    {
        return Err(err(ACTUAL_OUTPUT_CAPACITY_LIMIT));
    }
    let (gross, next_in, next_out) = if let Some(raw) = raw.filter(|raw| *raw != reserves) {
        quote_actual_exact_out(reserves, raw, scales, fee, &output.0, stable)?
    } else if stable {
        quote_stable_exact_out(reserves, scales, fee, &output.0)?
    } else {
        quote_volatile_exact_out(reserves[0], reserves[1], fee, &output.0)?
    };
    if raw == Some(reserves) {
        settlement_fee(&gross, &BigUint::from(fee))?;
    }
    let balances = if zero {
        [next_in, next_out]
    } else {
        [next_out, next_in]
    };
    Ok(ExactOutSwap {
        amount_in: Amount::checked(gross)?,
        amount_out: output.clone(),
        next_pool: next_pool(pool, balances)?,
    })
}

fn next_pool(pool: &Pool, balances: [BigUint; 2]) -> Result<Pool> {
    let [balance0, balance1] = balances;
    let mut next = pool.clone();
    let data = &mut *next;
    data.reserve0 = Amount::checked(balance0)?;
    data.reserve1 = Amount::checked(balance1)?;
    let state = data
        .stable
        .as_mut()
        .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?;
    if state.raw_balances().is_some() {
        state.raw_balance0 = Some(data.reserve0.clone());
        state.raw_balance1 = Some(data.reserve1.clone());
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lp_fee_numerator_width_uses_the_floored_amount_per_side() {
        let fee = BigUint::one();
        let max_fee = ((BigUint::one() << 256usize) - 1u8) / WAD;
        let last = (&max_fee + 1u8) * 10_000u64 - 1u8;
        assert_eq!(settlement_fee(&last, &fee).unwrap(), max_fee);
        assert_eq!(
            settlement_fee(&(last + 1u8), &fee).unwrap_err().0,
            UINT256_OVERFLOW
        );
    }

    #[test]
    fn stable_exact_out_is_minimal_with_mixed_decimals() {
        let reserves = [
            BigUint::from(17_000_000_000u64),
            BigUint::from(23u8) * 10u64.pow(18),
        ];
        let scales = [BigUint::from(10u64.pow(6)), BigUint::from(10u64.pow(18))];
        for (i, j, input) in [(0, 1, 3_000_000u64), (1, 0, 1_000_000_000_000_000u64)] {
            for fee in [0, 29, 300] {
                let exact_in = |gross: &BigUint| {
                    quote_exact_in_velodrome(
                        [&reserves[0], &reserves[1]],
                        [&scales[0], &scales[1]],
                        fee,
                        gross,
                        i == 0,
                        true,
                    )
                    .unwrap()
                    .amount_out
                };
                let output = exact_in(&BigUint::from(input));
                let (gross, next_in, next_out) = quote_stable_exact_out(
                    [&reserves[i], &reserves[j]],
                    [&scales[i], &scales[j]],
                    fee,
                    &output,
                )
                .unwrap();
                let decimals = [&scales[i], &scales[j]];
                let before = k_raw(&reserves[i], &reserves[j], decimals).unwrap();
                assert!(k_raw(&next_in, &next_out, decimals).unwrap() >= before);
                assert!(exact_in(&(&gross - 1u8)) < output);
                assert!(exact_in(&gross) >= output);
                assert_eq!(next_out, &reserves[j] - &output);
            }
        }
    }

    #[test]
    fn volatile_exact_out_is_minimal_across_fee_rounding() {
        let reserves = [BigUint::from(10_000u64), BigUint::from(20_000u64)];
        let scale = BigUint::from(10u8).pow(18);
        for (i, j) in [(0, 1), (1, 0)] {
            for fee in [0, 30, 300] {
                for desired in [10u64, 150, 333, 900] {
                    let output = BigUint::from(desired);
                    let (gross, next_in, next_out) =
                        quote_volatile_exact_out(&reserves[i], &reserves[j], fee, &output).unwrap();
                    let max_output = |input: &BigUint| {
                        quote_exact_in(
                            [&reserves[0], &reserves[1]],
                            [&scale, &scale],
                            fee,
                            input,
                            i == 0,
                            false,
                        )
                        .unwrap()
                        .amount_out
                    };
                    assert!(max_output(&(&gross - 1u8)) < output);
                    assert!(max_output(&gross) >= output);
                    assert_eq!(next_out, &reserves[j] - &output);
                    assert!(next_in * next_out >= &reserves[i] * &reserves[j]);
                }
            }
        }
    }
}
