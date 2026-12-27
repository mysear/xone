//! Small, independent Curve Crypto oracle used by the ExactOut tests.
//!
//! This intentionally does not import `xone_protocol_math::curve_crypto`.
//! The arithmetic below mirrors the pinned Vyper equations, including the
//! integer Newton updates, the fee rounding, and the `-1`/division order in
//! `get_dy`.  It is an amount-only oracle.  Full post-state replay is still
//! checked through the production ExactIn quote.

use num_bigint::BigUint;
use num_traits::{One, Zero};

const WAD_U64: u64 = 1_000_000_000_000_000_000;
const FEE_DENOM: u64 = 10_000_000_000;

fn wad() -> BigUint {
    BigUint::from(WAD_U64)
}
fn ten(n: u32) -> BigUint {
    BigUint::from(10u8).pow(n)
}
fn dist(a: &BigUint, b: &BigUint) -> BigUint {
    if a >= b {
        a - b
    } else {
        b - a
    }
}
fn div(a: &BigUint, b: &BigUint) -> BigUint {
    assert!(!b.is_zero(), "reference division by zero");
    a / b
}
fn geometric_mean(x: &[BigUint]) -> BigUint {
    let (x0, x1) = if x[0] >= x[1] {
        (&x[0], &x[1])
    } else {
        (&x[1], &x[0])
    };
    let mut d = x0.clone();
    for _ in 0..255 {
        let old = d.clone();
        d = div(&(d.clone() + div(&(x0 * x1), &d)), &BigUint::from(2u8));
        if dist(&d, &old) <= BigUint::one() || &dist(&d, &old) * wad() < d {
            return d;
        }
    }
    panic!("reference geometric mean did not converge")
}

fn newton_d(amp: &BigUint, gamma: &BigUint, xp: &[BigUint]) -> BigUint {
    let mut x = xp.to_vec();
    if x[0] < x[1] {
        x.swap(0, 1);
    }
    let mut d = &geometric_mean(&x) * 2u8;
    let sum = &x[0] + &x[1];
    let g = gamma + wad();
    for _ in 0..255 {
        let old = d.clone();
        let k = div(
            &(&div(&(BigUint::from(4_000_000_000_000_000_000u64) * &x[0]), &d) * &x[1]),
            &d,
        );
        let gk = dist(&g, &k) + 1u8;
        let m1a = div(&(wad() * &d), gamma);
        let m1b = div(&(&m1a * &gk), gamma);
        let m1 = div(&(&m1b * &gk * 10_000u32), amp);
        let m2 = div(&(&BigUint::from(4_000_000_000_000_000_000u64) * &k), &gk);
        let neg =
            &sum + div(&(&sum * &m2), &wad()) + div(&(&m1 * 2u8), &k) - div(&(&m2 * &d), &wad());
        let plus = div(&(&d * (&neg + &sum)), &neg);
        let mut minus = div(&(&d * &d), &neg);
        let adjust = div(
            &(div(&(&d * div(&m1, &neg)), &wad()) * dist(&wad(), &k)),
            &k,
        );
        if wad() > k {
            minus += adjust;
        } else {
            minus -= adjust;
        }
        d = if plus > minus {
            plus - minus
        } else {
            (&minus - &plus) / 2u8
        };
        if &dist(&d, &old) * ten(14) < std::cmp::max(ten(16), d.clone()) {
            return d;
        }
    }
    panic!("reference D did not converge")
}

fn newton_y(amp: &BigUint, gamma: &BigUint, xp: &[BigUint], d: &BigUint, j: usize) -> BigUint {
    let x = &xp[1 - j];
    let mut y = div(&(d * d), &(x * 4u8));
    let ki = div(&(BigUint::from(2_000_000_000_000_000_000u64) * x), d);
    let limit = std::cmp::max(
        std::cmp::max(x / ten(14), d / ten(14)),
        BigUint::from(100u8),
    );
    let g = gamma + wad();
    for _ in 0..255 {
        let old = y.clone();
        let k = div(&(&ki * &y * 2u8), d);
        let sum = x + &y;
        let gk = dist(&g, &k) + 1u8;
        let m1a = div(&(wad() * d), gamma);
        let m1b = div(&(&m1a * &gk), gamma);
        let m1 = div(&(&m1b * &gk * 10_000u32), amp);
        let m2 = div(
            &(wad() + BigUint::from(2_000_000_000_000_000_000u64) * &k),
            &gk,
        );
        let yf = &wad() * &y + &sum * &m2 + &m1;
        let dyf = d * &m2;
        if yf < dyf {
            y = old / 2u8;
            continue;
        }
        let yf = yf - dyf;
        let f = div(&yf, &y);
        let mut minus = div(&m1, &f);
        let plus = div(&(&yf + &wad() * d), &f) + div(&(&minus * &wad()), &k);
        minus += div(&(&wad() * &sum), &f);
        y = if plus < minus {
            old.clone() / 2u8
        } else {
            plus - minus
        };
        if dist(&y, &old) < std::cmp::max(limit.clone(), div(&y, &ten(14))) {
            return y;
        }
    }
    panic!("reference y did not converge")
}

fn dynamic_fee(
    xp: &[BigUint],
    mid_fee: &BigUint,
    out_fee: &BigUint,
    fee_gamma: &BigUint,
) -> BigUint {
    let sum = &xp[0] + &xp[1];
    let k = div(
        &(div(
            &(BigUint::from(4_000_000_000_000_000_000u64) * &xp[0]),
            &sum,
        ) * &xp[1]),
        &sum,
    );
    let f = div(&(fee_gamma * wad()), &(fee_gamma + wad() - &k));
    div(&(mid_fee * &f + out_fee * (wad() - &f)), &wad())
}

/// Returns the original contract's integer `dy` for one exact-in call.
#[allow(clippy::too_many_arguments)]
pub fn exact_in_amount_out(
    balances: &[BigUint],
    precisions: &[BigUint],
    amp: &BigUint,
    gamma: &BigUint,
    mid_fee: &BigUint,
    out_fee: &BigUint,
    fee_gamma: &BigUint,
    invariant: &BigUint,
    price_scale: &BigUint,
    future_a_gamma_time: u64,
    ramp_initial_amp: Option<&BigUint>,
    ramp_initial_gamma: Option<&BigUint>,
    ramp_initial_time: Option<u64>,
    timestamp: u64,
    input: &BigUint,
    i: usize,
    j: usize,
) -> BigUint {
    let (amp, gamma) = if timestamp < future_a_gamma_time {
        let ia = ramp_initial_amp.expect("ramp amp");
        let ig = ramp_initial_gamma.expect("ramp gamma");
        let it = ramp_initial_time.expect("ramp time");
        let duration = future_a_gamma_time - it;
        let elapsed = timestamp - it;
        let remaining = duration - elapsed;
        (
            div(&(ia * remaining + amp * elapsed), &BigUint::from(duration)),
            div(
                &(ig * remaining + gamma * elapsed),
                &BigUint::from(duration),
            ),
        )
    } else {
        (amp.clone(), gamma.clone())
    };
    let normalize = |b: &[BigUint]| -> Vec<BigUint> {
        vec![
            &b[0] * &precisions[0],
            div(&(&b[1] * price_scale * &precisions[1]), &wad()),
        ]
    };
    let old_xp = normalize(balances);
    let d = if future_a_gamma_time > 0 {
        newton_d(&amp, &gamma, &old_xp)
    } else {
        invariant.clone()
    };
    let mut next_balances = balances.to_vec();
    next_balances[i] += input;
    let mut xp = normalize(&next_balances);
    let y = newton_y(&amp, &gamma, &xp, &d, j);
    let mut dy = &xp[j] - &y - 1u8;
    xp[j] = y;
    if j > 0 {
        dy = div(&(dy * wad()), price_scale);
    }
    dy /= &precisions[j];
    let fee = dynamic_fee(&xp, mid_fee, out_fee, fee_gamma);
    dy.clone() - div(&(fee * dy), &BigUint::from(FEE_DENOM))
}
