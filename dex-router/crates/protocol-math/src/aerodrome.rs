use num_bigint::BigUint;
use num_traits::{One, Zero};
use xone_domain::{err, Result};

pub const VOLATILE_PROFILE: &str = "aerodrome-v2-volatile";
pub const STABLE_PROFILE: &str = "aerodrome-v2-stable";
pub const VELODROME_VOLATILE_PROFILE: &str = "velodrome-v2-volatile";
pub const VELODROME_STABLE_PROFILE: &str = "velodrome-v2-stable";
const UINT256_OVERFLOW: &str = "AERO_UINT256_OVERFLOW";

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
    quote_model(balances, decimals, fee, input, zero, stable, false)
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
    quote_model(balances, decimals, fee, input, zero, stable, true)
}
fn quote_model(
    balances: [&BigUint; 2],
    decimals: [&BigUint; 2],
    fee: u64,
    input: &BigUint,
    zero: bool,
    stable: bool,
    velodrome: bool,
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
    let mut next_balances = [balances[0].clone(), balances[1].clone()];
    next_balances[i] = add(balances[i], &effective)?;
    next_balances[j] = sub(balances[j], &amount_out)?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
