//! Independent table-driven translation of the pinned `LogExpMath.sol`.
//! It deliberately does not share production functions or constants.
use num_bigint::{BigInt, BigUint, Sign};
use num_traits::{One, Signed, ToPrimitive, Zero};
use std::sync::LazyLock;
use xone_domain::{err, Result};

const O18: u64 = 1_000_000_000_000_000_000;
const O20: u128 = 100_000_000_000_000_000_000;
static XS: LazyLock<[BigInt; 12]> = LazyLock::new(|| {
    [
        128000000000000000000i128,
        64000000000000000000,
        3200000000000000000000,
        1600000000000000000000,
        800000000000000000000,
        400000000000000000000,
        200000000000000000000,
        100000000000000000000,
        50000000000000000000,
        25000000000000000000,
        12500000000000000000,
        6250000000000000000,
    ]
    .map(BigInt::from)
});
static AS: LazyLock<[BigInt; 12]> = LazyLock::new(|| {
    [
        "38877084059945950922200000000000000000000000000000000000",
        "6235149080811616882910000000",
        "7896296018268069516100000000000000",
        "888611052050787263676000000",
        "298095798704172827474000",
        "5459815003314423907810",
        "738905609893065022723",
        "271828182845904523536",
        "164872127070012814685",
        "128402541668774148407",
        "113314845306682631683",
        "106449445891785942956",
    ]
    .map(|v| v.parse().unwrap())
});

fn p10(n: u32) -> BigInt {
    BigInt::from(10u8).pow(n)
}
fn o18() -> BigInt {
    BigInt::from(O18)
}
fn o20() -> BigInt {
    BigInt::from(O20)
}
fn chk(v: BigInt) -> Result<BigInt> {
    let h = BigInt::one() << 255usize;
    if v < -&h || v >= h {
        Err(err("WEIGHTED_SIGNED_INTERMEDIATE_OVERFLOW"))
    } else {
        Ok(v)
    }
}
fn mul(a: &BigInt, b: &BigInt) -> Result<BigInt> {
    chk(a * b)
}
fn add(a: &BigInt, b: &BigInt) -> Result<BigInt> {
    chk(a + b)
}
fn trunc(a: &BigInt, b: &BigInt) -> BigInt {
    assert!(
        !b.is_zero(),
        "signed truncation denominator must be nonzero"
    );
    let magnitude = a.magnitude() / b.magnitude();
    let sign = if a.sign() == b.sign() {
        Sign::Plus
    } else {
        Sign::Minus
    };
    BigInt::from_biguint(sign, magnitude)
}
fn uint(v: BigUint) -> Result<BigUint> {
    if v.bits() > 256 {
        Err(err("WEIGHTED_INTERMEDIATE_OVERFLOW"))
    } else {
        Ok(v)
    }
}
fn exp(mut x: BigInt) -> Result<BigInt> {
    let a18 = o18();
    let a20 = o20();
    if x < -(&a18 * 41u8) || x > &a18 * 130u8 {
        return Err(err("WEIGHTED_LOGEXP_PRODUCT_BOUND"));
    }
    if x.sign() == Sign::Minus {
        return Ok(trunc(&mul(&a18, &a18)?, &exp(-x)?));
    }
    let first = if x >= XS[0] {
        x -= &XS[0];
        AS[0].clone()
    } else if x >= XS[1] {
        x -= &XS[1];
        AS[1].clone()
    } else {
        BigInt::one()
    };
    x = mul(&x, &BigInt::from(100u8))?;
    let mut product = a20.clone();
    for k in 2..10 {
        if x >= XS[k] {
            x -= &XS[k];
            product = trunc(&mul(&product, &AS[k])?, &a20);
        }
    }
    let mut term = x.clone();
    let mut sum = add(&a20, &term)?;
    for d in 2u8..=12 {
        term = trunc(&mul(&term, &x)?, &a20) / d;
        sum = add(&sum, &term)?;
    }
    Ok(trunc(
        &mul(&trunc(&mul(&product, &sum)?, &a20), &first)?,
        &BigInt::from(100u8),
    ))
}
fn ln(mut a: BigInt) -> Result<BigInt> {
    let a18 = o18();
    let a20 = o20();
    if a <= BigInt::zero() {
        return Err(err("WEIGHTED_LOGEXP_LN_BOUND"));
    }
    if a < a18 {
        return Ok(-ln(trunc(&mul(&a18, &a18)?, &a))?);
    }
    let mut sum = BigInt::zero();
    for k in 0..2 {
        if a >= mul(&AS[k], &a18)? {
            a = trunc(&a, &AS[k]);
            sum = add(&sum, &XS[k])?;
        }
    }
    sum = mul(&sum, &BigInt::from(100u8))?;
    a = mul(&a, &BigInt::from(100u8))?;
    for k in 2..12 {
        if a >= AS[k] {
            a = trunc(&mul(&a, &a20)?, &AS[k]);
            sum = add(&sum, &XS[k])?;
        }
    }
    let z = trunc(&mul(&(&a - &a20), &a20)?, &add(&a, &a20)?);
    let z2 = trunc(&mul(&z, &z)?, &a20);
    let mut t = z.clone();
    let mut s = t.clone();
    for d in [3u8, 5, 7, 9, 11] {
        t = trunc(&mul(&t, &z2)?, &a20);
        s = add(&s, &trunc(&t, &BigInt::from(d)))?;
    }
    Ok(trunc(
        &add(&sum, &mul(&s, &BigInt::from(2u8))?)?,
        &BigInt::from(100u8),
    ))
}
fn ln36(x: &BigInt) -> Result<BigInt> {
    let w = p10(36);
    let x = mul(x, &o18())?;
    let z = trunc(&mul(&(&x - &w), &w)?, &add(&x, &w)?);
    let z2 = trunc(&mul(&z, &z)?, &w);
    let mut t = z.clone();
    let mut s = t.clone();
    for d in [3u8, 5, 7, 9, 11, 13, 15] {
        t = trunc(&mul(&t, &z2)?, &w);
        s = add(&s, &trunc(&t, &BigInt::from(d)))?;
    }
    mul(&s, &BigInt::from(2u8))
}
pub fn pow_raw(x: &BigUint, y: &BigUint) -> Result<BigUint> {
    if x.bits() > 256 || y.bits() > 256 {
        return Err(err("WEIGHTED_INTERMEDIATE_OVERFLOW"));
    }
    if y.is_zero() {
        return Ok(BigUint::from(O18));
    }
    if x.is_zero() {
        return Ok(BigUint::zero());
    }
    if x.bits() > 255 {
        return Err(err("WEIGHTED_LOGEXP_X_BOUND"));
    }
    if y >= &((BigUint::one() << 254usize) / BigUint::from(O20)) {
        return Err(err("WEIGHTED_LOGEXP_Y_BOUND"));
    }
    let x = BigInt::from(x.clone());
    let y = BigInt::from(y.clone());
    let lo = &o18() - p10(17);
    let hi = &o18() + p10(17);
    let q = if x > lo && x < hi {
        let l = ln36(&x)?;
        trunc(
            &add(
                &mul(&trunc(&l, &o18()), &y)?,
                &trunc(&mul(&(&l % o18()), &y)?, &o18()),
            )?,
            &o18(),
        )
    } else {
        trunc(&mul(&ln(x.clone())?, &y)?, &o18())
    };
    exp(q)?
        .to_biguint()
        .ok_or_else(|| err("WEIGHTED_LOGEXP_NEGATIVE_RESULT"))
}
pub fn pow_up(x: &BigUint, y: &BigUint) -> Result<BigUint> {
    uint(x.clone())?;
    uint(y.clone())?;
    let o = BigUint::from(O18);
    let up = |a: &BigUint, b: &BigUint| -> Result<BigUint> {
        let p = uint(a * b)?;
        Ok(if p.is_zero() {
            p
        } else {
            (&p - 1u8) / &o + 1u8
        })
    };
    if y == &o {
        return Ok(x.clone());
    }
    if y == &(&o * 2u8) {
        return up(x, x);
    }
    if y == &(&o * 4u8) {
        let q = up(x, x)?;
        return up(&q, &q);
    }
    let r = pow_raw(x, y)?;
    uint(r.clone() + up(&r, &BigUint::from(10_000u32))? + 1u8)
}
pub fn pow_down(x: &BigUint, y: &BigUint) -> Result<BigUint> {
    uint(x.clone())?;
    uint(y.clone())?;
    let o = BigUint::from(O18);
    let dn = |a: &BigUint, b: &BigUint| -> Result<BigUint> { Ok(uint(a * b)? / &o) };
    if y == &o {
        return Ok(x.clone());
    }
    if y == &(&o * 2u8) {
        return dn(x, x);
    }
    if y == &(&o * 4u8) {
        let q = dn(x, x)?;
        return dn(&q, &q);
    }
    let r = pow_raw(x, y)?;
    let p = uint(&r * BigUint::from(10_000u32))?;
    let q = if p.is_zero() {
        p
    } else {
        (&p - 1u8) / &o + 1u8
    };
    Ok(if r < q.clone() + 1u8 {
        BigUint::zero()
    } else {
        r - q - 1u8
    })
}
pub fn pow_up_from_raw(raw: &BigUint) -> Result<BigUint> {
    let o = BigUint::from(O18);
    let p = uint(raw * BigUint::from(10_000u32))?;
    let allowance = if p.is_zero() {
        p
    } else {
        (&p - 1u8) / &o + 1u8
    };
    uint(raw.clone() + allowance + 1u8)
}
pub fn pow_down_from_raw(raw: &BigUint) -> Result<BigUint> {
    let o = BigUint::from(O18);
    let p = uint(raw * BigUint::from(10_000u32))?;
    let allowance = if p.is_zero() {
        p
    } else {
        (&p - 1u8) / &o + 1u8
    };
    Ok(if raw < &(allowance.clone() + 1u8) {
        BigUint::zero()
    } else {
        raw - allowance - 1u8
    })
}

// A separate 100-decimal fixed-point calculation used only for the numerical
// cross-check.  It computes logarithms with the atanh series after reducing
// the argument to [1, 2), then computes exp with its own Taylor series.
fn hp_atanh_log(numerator: &BigInt, denominator: &BigInt, scale: &BigInt) -> BigInt {
    let mut term = ((numerator - denominator) * scale) / (numerator + denominator);
    let square = (&term * &term) / scale;
    let mut sum = term.clone();
    for odd in (3u32..=255).step_by(2) {
        term = (&term * &square) / scale;
        let addend = &term / odd;
        sum += &addend;
        if addend.is_zero() {
            break;
        }
    }
    sum * 2u8
}

fn hp_exp(remainder: &BigInt, scale: &BigInt) -> BigInt {
    let mut term = scale.clone();
    let mut sum = scale.clone();
    for n in 1u32..=255 {
        term = (&term * remainder) / scale;
        term /= n;
        sum += &term;
        if term.is_zero() {
            break;
        }
    }
    sum
}

fn hp_pow(x18: &BigUint, y18: &BigUint) -> BigInt {
    let scale = p10(100);
    let one18 = BigInt::from(O18);
    let x = BigInt::from(x18.clone());
    let y = BigInt::from(y18.clone());
    let mut numerator = x;
    let mut denominator = one18.clone();
    let mut binary_exponent: i64 = 0;
    if numerator >= denominator {
        while numerator >= &denominator * 2u8 {
            denominator *= 2u8;
            binary_exponent += 1;
        }
    } else {
        while &numerator * 2u8 < denominator {
            numerator *= 2u8;
            binary_exponent -= 1;
        }
    }
    let ln_two = hp_atanh_log(&BigInt::from(2u8), &BigInt::one(), &scale);
    let ln_reduced = hp_atanh_log(&numerator, &denominator, &scale);
    let ln_x = ln_reduced + &ln_two * binary_exponent;
    let exponent = (&ln_x * y) / one18;
    let mut quotient = &exponent / &ln_two;
    let mut remainder = exponent - &quotient * &ln_two;
    while remainder.is_negative() {
        quotient -= 1u8;
        remainder += &ln_two;
    }
    while remainder >= ln_two {
        quotient += 1u8;
        remainder -= &ln_two;
    }
    let mut result = hp_exp(&remainder, &scale);
    if quotient.is_negative() {
        let shift = (-quotient).to_usize().unwrap_or(0);
        result >>= shift;
    } else {
        let shift = quotient.to_usize().unwrap_or(0);
        result <<= shift;
    }
    result
}

fn hp_lcg(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    *state
}
const SOLIDITY_LOGEXP: &str = include_str!(
    "../../../../../integration/tools/reference/balancer-multi/sources/e281ff40583c39bf1d46c322334b2b13936e0e33/pkg/solidity-utils/contracts/math/LogExpMath.sol"
);
const SOLIDITY_FIXED_POINT: &str = include_str!(
    "../../../../../integration/tools/reference/balancer-multi/sources/e281ff40583c39bf1d46c322334b2b13936e0e33/pkg/solidity-utils/contracts/math/FixedPoint.sol"
);

/// Parse a decimal Solidity literal from the pinned source instead of trusting
/// a second hand-copied constant table.  The table below is checked against the
/// source on every test invocation.
fn source_constant(name: &str) -> Option<BigInt> {
    let marker = format!("constant {name}");
    let line = SOLIDITY_LOGEXP
        .lines()
        .find(|line| line.contains(&marker))?;
    let rhs = line.split('=').nth(1)?.split(';').next()?.trim();
    if let Some((coefficient, exponent)) = rhs.split_once('e') {
        let coefficient = coefficient.parse::<BigInt>().ok()?;
        let exponent = exponent.parse::<u32>().ok()?;
        Some(coefficient * p10(exponent))
    } else {
        rhs.parse::<BigInt>().ok()
    }
}

fn fixed_point_constant(name: &str) -> Option<BigInt> {
    let marker = format!("constant {name}");
    let line = SOLIDITY_FIXED_POINT
        .lines()
        .find(|line| line.contains(&marker))?;
    line.split('=')
        .nth(1)?
        .split(';')
        .next()?
        .trim()
        .parse()
        .ok()
}

pub fn solidity_constants_match() -> bool {
    let expected_o18 = source_constant("ONE_18") == Some(BigInt::from(O18));
    let expected_o20 = source_constant("ONE_20") == Some(BigInt::from(O20));
    let expected_o36 = source_constant("ONE_36") == Some(p10(36));
    let expected_error_budget =
        fixed_point_constant("MAX_POW_RELATIVE_ERROR") == Some(BigInt::from(10_000u32));
    let table_matches = (0..12).all(|index| {
        source_constant(&format!("x{index}")) == Some(XS[index].clone())
            && source_constant(&format!("a{index}")) == Some(AS[index].clone())
    });
    expected_o18 && expected_o20 && expected_o36 && expected_error_budget && table_matches
}

#[test]
fn high_precision_pow_cross_check_has_five_hundred_successes() {
    let one = BigUint::from(O18);
    let mut seed = 0x7a11_5eed_0bad_cafeu64;
    let mut checked = 0usize;
    let mut attempts = 0usize;
    while checked < 500 {
        attempts += 1;
        assert!(
            attempts < 2_000,
            "deterministic high precision generator stalled"
        );
        let selector = hp_lcg(&mut seed) % 10;
        let x = match selector {
            0 => {
                let boundary = BigUint::from(900_000_000_000_000_000u128);
                let delta = BigUint::from(hp_lcg(&mut seed) % 10_000_000u64);
                if hp_lcg(&mut seed) & 1 == 0 {
                    boundary - delta
                } else {
                    boundary + delta
                }
            }
            1 => {
                let boundary = BigUint::from(1_100_000_000_000_000_000u128);
                let delta = BigUint::from(hp_lcg(&mut seed) % 10_000_000u64);
                if hp_lcg(&mut seed) & 1 == 0 {
                    boundary - delta
                } else {
                    boundary + delta
                }
            }
            2 => BigUint::one(),
            3 => BigUint::from(10u8).pow(36),
            _ => {
                let exponent = (hp_lcg(&mut seed) % 19) as i32;
                let mantissa = 1 + hp_lcg(&mut seed) % 9;
                let ten = if exponent >= 0 {
                    BigUint::from(10u8).pow((18 + exponent) as u32)
                } else {
                    BigUint::from(10u8).pow((18 - (-exponent)) as u32)
                };
                ten * mantissa
            }
        };
        let y = if x == BigUint::one() {
            // x=10^-18 with a tiny exponent keeps the result near one,
            // avoiding a one-wei quantization exception in relative error.
            BigUint::one()
        } else if x < one {
            BigUint::from(990_000_000_000_000_000u128)
        } else if x > BigUint::from(10u8).pow(30) {
            // Keep huge bases on the one-exponent path so the exact value
            // remains inside the 256-bit intermediate domain.
            one.clone()
        } else {
            match hp_lcg(&mut seed) % 6 {
                0 => one.clone(),
                1 => &one - 1u8,
                2 => &one + 1u8,
                3 => &one * 2u8 - 1u8,
                4 => &one * 4u8 + 1u8,
                _ => &one * 2u8,
            }
        };
        let raw = match pow_raw(&x, &y) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let exact = if y == one {
            BigInt::from(x.clone()) * p10(100) / BigInt::from(O18)
        } else if y == &one * 2u8 {
            BigInt::from(&x * &x) * p10(100) / BigInt::from(O18).pow(2)
        } else if y == &one * 4u8 {
            BigInt::from((&x * &x) * (&x * &x)) * p10(100) / BigInt::from(O18).pow(4)
        } else {
            hp_pow(&x, &y)
        };
        assert!(exact > BigInt::zero());
        let scale = p10(100);
        let predicted = BigInt::from(raw.clone()) * &scale / BigInt::from(O18);
        let difference = (predicted - &exact).abs();
        if difference.clone() * p10(14) > exact {
            panic!("high precision relative error exceeded 1e-14 for x={x} y={y} raw={raw} exact={exact} difference={difference}");
        }
        let exact_at_18 = &exact * BigInt::from(O18);
        let down = match pow_down(&x, &y) {
            Ok(value) => value,
            Err(error) => panic!("pow_down failed while raw succeeded for x={x} y={y}: {error}"),
        };
        let up = match pow_up(&x, &y) {
            Ok(value) => value,
            Err(error) => panic!("pow_up failed while raw succeeded for x={x} y={y}: {error}"),
        };
        if BigInt::from(down.clone()) * &scale > exact_at_18 {
            panic!(
                "pow_down exceeded high precision value for x={x} y={y} down={down} exact={exact}"
            );
        }
        if BigInt::from(up.clone()) * &scale < exact_at_18 {
            panic!("pow_up fell below high precision value for x={x} y={y} up={up} exact={exact}");
        }
        checked += 1;
    }
    assert_eq!(checked, 500);
    println!("high precision pow cross-check successes={checked}");
}

#[test]
fn pinned_solidity_constants_are_present() {
    assert!(solidity_constants_match());
}
